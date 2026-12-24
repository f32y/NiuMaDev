//! Single-owner actor state machine coordinating leases, idle timers, restarts, and shutdowns
//! for managed and shared MCP servers.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ChatId, McpServerId};
use nmd_storage::mcp::{McpServerConfig, McpSharedIdleShutdown, McpTransportConfig};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{debug, warn};

use super::gateway::SharedMcpHttpGateway;
use super::launcher::{
    compute_shared_mcp_fingerprint, resolve_effective_cwd, start_shared_instance,
};
use super::{
    ActorInternalEvent, RunningBackend, SharedMcpCommand, SharedMcpState, SharedMcpStatus,
};
use crate::error::ChatError;

struct PendingWaiter {
    chat_id: Option<ChatId>,
    reply: oneshot::Sender<Result<McpServerConfig, ChatError>>,
}

struct ManagedEntry {
    server_id: McpServerId,
    generation: u64,
    fingerprint: String,
    state: EntryState,
    active_chats: HashSet<ChatId>,
    idle_epoch: u64,
    idle_armed: bool,
}

enum EntryState {
    Starting {
        waiters: Vec<PendingWaiter>,
    },
    Running {
        resolved_config: Box<McpServerConfig>,
        endpoint_url: String,
        state_type: SharedMcpState,
        detail: Option<String>,
        backend: RunningBackend,
    },
    Failed {
        detail: String,
    },
}

pub(super) async fn run_shared_mcp_actor(
    mut cmd_rx: mpsc::UnboundedReceiver<SharedMcpCommand>,
    snapshot_tx: watch::Sender<Arc<[SharedMcpStatus]>>,
    initial_idle_shutdown: McpSharedIdleShutdown,
    idle_duration_override: Option<Duration>,
) {
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel();

    let mut actor = SharedMcpActor {
        snapshot_tx,
        internal_tx,
        idle_shutdown: initial_idle_shutdown,
        idle_duration_override,
        gateway: None,
        entries: BTreeMap::new(),
        chat_leases: HashMap::new(),
        terminating: HashMap::new(),
        next_generation: 1,
    };

    loop {
        tokio::select! {
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    actor.shutdown_all().await;

                    break;
                };

                if let SharedMcpCommand::Shutdown { reply } = cmd {
                    actor.shutdown_all().await;

                    let _ = reply.send(());

                    break;
                }

                actor.handle_command(cmd).await;
            }

            event = internal_rx.recv() => {
                if let Some(event) = event {
                    actor.handle_internal_event(event).await;
                }
            }
        }
    }
}

struct SharedMcpActor {
    snapshot_tx: watch::Sender<Arc<[SharedMcpStatus]>>,
    internal_tx: mpsc::UnboundedSender<ActorInternalEvent>,
    idle_shutdown: McpSharedIdleShutdown,
    idle_duration_override: Option<Duration>,
    gateway: Option<Arc<SharedMcpHttpGateway>>,
    entries: BTreeMap<McpServerId, ManagedEntry>,
    chat_leases: HashMap<ChatId, HashSet<McpServerId>>,
    terminating: HashMap<McpServerId, JoinHandle<()>>,
    next_generation: u64,
}

impl SharedMcpActor {
    fn alloc_generation(&mut self) -> u64 {
        let next = self.next_generation;

        self.next_generation = self.next_generation.wrapping_add(1).max(1);

        next
    }

    fn effective_idle_duration(&self) -> Option<Duration> {
        match self.idle_shutdown {
            McpSharedIdleShutdown::Immediate => Some(Duration::ZERO),
            McpSharedIdleShutdown::Never => None,
            McpSharedIdleShutdown::FiveMinutes | McpSharedIdleShutdown::TenMinutes => self
                .idle_duration_override
                .or(self.idle_shutdown.duration()),
        }
    }

    async fn ensure_gateway(&mut self) -> Result<Arc<SharedMcpHttpGateway>, ChatError> {
        if let Some(ref gw) = self.gateway {
            return Ok(Arc::clone(gw));
        }

        let gw = SharedMcpHttpGateway::start().await?;

        self.gateway = Some(Arc::clone(&gw));

        Ok(gw)
    }

    async fn handle_command(&mut self, cmd: SharedMcpCommand) {
        match cmd {
            SharedMcpCommand::Ensure {
                chat_id,
                server,
                cwd,
                reply,
            } => {
                self.handle_ensure(chat_id, *server, cwd, reply).await;
            }
            SharedMcpCommand::StopServer { server_id, reply } => {
                self.stop_entry_bg(&server_id);
                self.publish_snapshot();

                let pending_term = self.terminating.remove(&server_id);

                tokio::spawn(async move {
                    if let Some(handle) = pending_term {
                        let _ = handle.await;
                    }

                    let _ = reply.send(());
                });
            }
            SharedMcpCommand::RestartServer { server, cwd, reply } => {
                let server_id = server.id.clone();

                self.stop_entry_bg(&server_id);
                self.publish_snapshot();

                let (start_tx, start_rx) = oneshot::channel();

                self.handle_ensure(None, *server, cwd, start_tx).await;

                let snapshot_rx = self.snapshot_tx.subscribe();

                tokio::spawn(async move {
                    let result = match start_rx.await {
                        Ok(Ok(_)) => {
                            let status = snapshot_rx
                                .borrow()
                                .iter()
                                .find(|item| item.server_id == server_id)
                                .cloned()
                                .unwrap_or(SharedMcpStatus {
                                    server_id,
                                    state: SharedMcpState::Running,
                                    endpoint_url: None,
                                    active_sessions: 0,
                                    detail: None,
                                });

                            Ok(status)
                        }
                        Ok(Err(err)) => Err(err),
                        Err(_) => Err(ChatError::not_ready("Shared MCP restart interrupted")),
                    };

                    let _ = reply.send(result);
                });
            }
            SharedMcpCommand::InvalidateServer { server_id } => {
                self.stop_entry_bg(&server_id);
                self.publish_snapshot();
            }
            SharedMcpCommand::ReleaseChat { chat_id } => {
                self.handle_release_chat(&chat_id).await;
            }
            SharedMcpCommand::SetIdleShutdown { policy } => {
                self.handle_set_idle_shutdown(policy).await;
            }
            SharedMcpCommand::Shutdown { .. } => {}
        }
    }

    async fn handle_ensure(
        &mut self,
        chat_id: Option<ChatId>,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
        reply: oneshot::Sender<Result<McpServerConfig, ChatError>>,
    ) {
        if !server.transport.is_managed_or_shared() {
            let _ = reply.send(Ok(server));

            return;
        }

        let effective_cwd = resolve_effective_cwd(&server, cwd);
        let fingerprint = compute_shared_mcp_fingerprint(&server, effective_cwd.as_ref());
        let server_id = server.id.clone();

        // Check existing entry for fast-path reuse or singleflight coalescing.
        let mut needs_stop_before_start = false;

        if let Some(entry) = self.entries.get_mut(&server_id) {
            if entry.fingerprint == fingerprint {
                match &mut entry.state {
                    EntryState::Running {
                        resolved_config,
                        state_type,
                        backend,
                        ..
                    } => {
                        let still_alive = match backend {
                            RunningBackend::HostedProcess(hosted) => {
                                hosted.process.try_exit_status().is_none()
                            }
                            RunningBackend::StdioProxy { upstream, .. } => upstream.is_alive(),
                            RunningBackend::ExternalReused => {
                                // Re-verify external port reachability asynchronously via fresh probe below.
                                false
                            }
                        };

                        if still_alive && *state_type == SharedMcpState::Running {
                            let resolved = resolved_config.as_ref().clone();

                            entry.idle_armed = false;
                            entry.idle_epoch = entry.idle_epoch.wrapping_add(1);

                            if let Some(cid) = chat_id {
                                entry.active_chats.insert(cid.clone());

                                self.chat_leases
                                    .entry(cid)
                                    .or_default()
                                    .insert(server_id.clone());
                            }

                            self.publish_snapshot();

                            let _ = reply.send(Ok(resolved));

                            return;
                        }

                        needs_stop_before_start = true;
                    }
                    EntryState::Starting { waiters } => {
                        waiters.push(PendingWaiter { chat_id, reply });

                        return;
                    }
                    EntryState::Failed { .. } => {
                        needs_stop_before_start = true;
                    }
                }
            } else {
                needs_stop_before_start = true;
            }
        }

        if needs_stop_before_start {
            // Preserve any existing active chats across an external re-probe / restart if same server.
            self.stop_entry_keep_leases_bg(&server_id);
        }

        let gateway = if matches!(
            server.transport,
            McpTransportConfig::Stdio {
                share_via_http: true,
                ..
            }
        ) {
            match self.ensure_gateway().await {
                Ok(gw) => Some(gw),
                Err(err) => {
                    let detail = format!("Failed starting local HTTP MCP gateway: {err}");
                    let generation = self.alloc_generation();

                    self.entries.insert(
                        server_id.clone(),
                        ManagedEntry {
                            server_id,
                            generation,
                            fingerprint,
                            state: EntryState::Failed {
                                detail: detail.clone(),
                            },
                            active_chats: HashSet::new(),
                            idle_epoch: 0,
                            idle_armed: false,
                        },
                    );

                    self.publish_snapshot();

                    let _ = reply.send(Err(ChatError::internal(detail)));

                    return;
                }
            }
        } else {
            None
        };

        let generation = self.alloc_generation();

        let existing_leases = self
            .entries
            .get(&server_id)
            .map(|e| e.active_chats.clone())
            .unwrap_or_default();

        self.entries.insert(
            server_id.clone(),
            ManagedEntry {
                server_id: server_id.clone(),
                generation,
                fingerprint,
                state: EntryState::Starting {
                    waiters: vec![PendingWaiter { chat_id, reply }],
                },
                active_chats: existing_leases,
                idle_epoch: 0,
                idle_armed: false,
            },
        );

        self.publish_snapshot();

        let internal_tx = self.internal_tx.clone();
        let prior_termination = self.terminating.remove(&server_id);

        tokio::spawn(async move {
            // Wait for any prior instance of this server to finish terminating before probing or
            // re-binding its fixed port.
            if let Some(handle) = prior_termination {
                let _ = handle.await;
            }

            let outcome = start_shared_instance(
                server,
                effective_cwd,
                gateway,
                generation,
                internal_tx.clone(),
            )
            .await
            .map(Box::new);

            let _ = internal_tx.send(ActorInternalEvent::StartupFinished {
                server_id,
                generation,
                outcome,
            });
        });
    }

    async fn handle_internal_event(&mut self, event: ActorInternalEvent) {
        match event {
            ActorInternalEvent::StartupFinished {
                server_id,
                generation,
                outcome,
            } => {
                let is_current = self
                    .entries
                    .get(&server_id)
                    .is_some_and(|entry| entry.generation == generation);

                if !is_current {
                    if let Ok(instance) = outcome {
                        shutdown_backend(self.gateway.as_ref(), instance.backend).await;
                    }

                    return;
                }

                let Some(entry) = self.entries.get_mut(&server_id) else {
                    if let Ok(instance) = outcome {
                        shutdown_backend(self.gateway.as_ref(), instance.backend).await;
                    }

                    return;
                };

                let waiters = match mem::replace(
                    &mut entry.state,
                    EntryState::Failed {
                        detail: String::new(),
                    },
                ) {
                    EntryState::Starting { waiters } => waiters,
                    other => {
                        entry.state = other;

                        if let Ok(instance) = outcome {
                            shutdown_backend(self.gateway.as_ref(), instance.backend).await;
                        }

                        return;
                    }
                };

                match outcome {
                    Ok(instance) => {
                        let resolved = instance.resolved_config.clone();

                        for waiter in waiters {
                            if let Some(cid) = waiter.chat_id {
                                entry.active_chats.insert(cid.clone());

                                self.chat_leases
                                    .entry(cid)
                                    .or_default()
                                    .insert(server_id.clone());
                            }

                            let _ = waiter.reply.send(Ok(resolved.clone()));
                        }

                        entry.idle_armed = false;
                        entry.idle_epoch = entry.idle_epoch.wrapping_add(1);

                        entry.state = EntryState::Running {
                            resolved_config: Box::new(instance.resolved_config),
                            endpoint_url: instance.endpoint_url,
                            state_type: instance.state_type,
                            detail: instance.detail,
                            backend: instance.backend,
                        };
                    }
                    Err(detail) => {
                        for waiter in waiters {
                            let _ = waiter.reply.send(Err(ChatError::not_ready(detail.clone())));
                        }

                        entry.state = EntryState::Failed { detail };
                    }
                }

                self.publish_snapshot();
            }
            ActorInternalEvent::ProcessExited {
                server_id,
                generation,
                reason,
            } => {
                let mut exited_backend = None;

                if let Some(entry) = self.entries.get_mut(&server_id)
                    && entry.generation == generation
                    && matches!(entry.state, EntryState::Running { .. })
                {
                    let prev = mem::replace(
                        &mut entry.state,
                        EntryState::Failed {
                            detail: reason.clone(),
                        },
                    );

                    if let EntryState::Running { backend, .. } = prev {
                        exited_backend = Some(backend);
                    }

                    entry.idle_armed = false;
                    entry.idle_epoch = entry.idle_epoch.wrapping_add(1);

                    warn!(
                        server_id = server_id.as_str(),
                        reason = %reason,
                        "shared/managed MCP server exited unexpectedly"
                    );
                }

                if let Some(backend) = exited_backend {
                    shutdown_backend(self.gateway.as_ref(), backend).await;

                    self.publish_snapshot();
                }
            }
            ActorInternalEvent::IdleTimerFired {
                server_id,
                generation,
                idle_epoch,
            } => {
                let should_stop = self.entries.get(&server_id).is_some_and(|entry| {
                    entry.generation == generation
                        && entry.idle_epoch == idle_epoch
                        && entry.idle_armed
                        && entry.active_chats.is_empty()
                });

                if should_stop {
                    debug!(
                        server_id = server_id.as_str(),
                        "stopping idle shared/managed MCP server"
                    );

                    self.stop_entry_bg(&server_id);
                    self.publish_snapshot();
                }
            }
        }
    }

    async fn handle_release_chat(&mut self, chat_id: &ChatId) {
        let Some(leased_servers) = self.chat_leases.remove(chat_id) else {
            return;
        };

        let idle_duration = self.effective_idle_duration();

        let mut immediate_stops = Vec::new();
        let mut changed = false;

        for server_id in leased_servers {
            let Some(entry) = self.entries.get_mut(&server_id) else {
                continue;
            };

            if !entry.active_chats.remove(chat_id) {
                continue;
            }

            changed = true;

            if entry.active_chats.is_empty() && matches!(entry.state, EntryState::Running { .. }) {
                match idle_duration {
                    Some(dur) if dur.is_zero() => {
                        immediate_stops.push(server_id);
                    }
                    Some(dur) => {
                        entry.idle_armed = true;
                        entry.idle_epoch = entry.idle_epoch.wrapping_add(1);

                        let gen_id = entry.generation;
                        let epoch = entry.idle_epoch;
                        let tx = self.internal_tx.clone();
                        let sid = server_id.clone();

                        tokio::spawn(async move {
                            sleep(dur).await;

                            let _ = tx.send(ActorInternalEvent::IdleTimerFired {
                                server_id: sid,
                                generation: gen_id,
                                idle_epoch: epoch,
                            });
                        });
                    }
                    None => {
                        entry.idle_armed = false;
                    }
                }
            }
        }

        for server_id in immediate_stops {
            self.stop_entry_bg(&server_id);
        }

        if changed {
            self.publish_snapshot();
        }
    }

    async fn handle_set_idle_shutdown(&mut self, policy: McpSharedIdleShutdown) {
        if self.idle_shutdown == policy {
            return;
        }

        self.idle_shutdown = policy;

        let new_duration = self.effective_idle_duration();

        let mut immediate_stops = Vec::new();

        for (server_id, entry) in &mut self.entries {
            if !entry.idle_armed
                || !entry.active_chats.is_empty()
                || !matches!(entry.state, EntryState::Running { .. })
            {
                continue;
            }

            entry.idle_epoch = entry.idle_epoch.wrapping_add(1);

            match new_duration {
                Some(dur) if dur.is_zero() => {
                    immediate_stops.push(server_id.clone());
                }
                Some(dur) => {
                    let gen_id = entry.generation;
                    let epoch = entry.idle_epoch;
                    let tx = self.internal_tx.clone();
                    let sid = server_id.clone();

                    tokio::spawn(async move {
                        sleep(dur).await;

                        let _ = tx.send(ActorInternalEvent::IdleTimerFired {
                            server_id: sid,
                            generation: gen_id,
                            idle_epoch: epoch,
                        });
                    });
                }
                None => {
                    entry.idle_armed = false;
                }
            }
        }

        if !immediate_stops.is_empty() {
            for server_id in immediate_stops {
                self.stop_entry_bg(&server_id);
            }

            self.publish_snapshot();
        }
    }

    fn enqueue_backend_shutdown(&mut self, server_id: McpServerId, backend: RunningBackend) {
        if let RunningBackend::StdioProxy { ref route_id, .. } = backend
            && let Some(ref gw) = self.gateway
        {
            gw.unregister_route(route_id);
        }

        if matches!(backend, RunningBackend::ExternalReused) {
            return;
        }

        let prev = self.terminating.remove(&server_id);

        let handle = tokio::spawn(async move {
            if let Some(prev_handle) = prev {
                let _ = prev_handle.await;
            }

            shutdown_backend(None, backend).await;
        });

        self.terminating.insert(server_id, handle);
    }

    fn stop_entry_bg(&mut self, server_id: &McpServerId) {
        let Some(entry) = self.entries.remove(server_id) else {
            return;
        };

        for cid in &entry.active_chats {
            if let Some(set) = self.chat_leases.get_mut(cid) {
                set.remove(server_id);
            }
        }

        match entry.state {
            EntryState::Starting { waiters } => {
                for waiter in waiters {
                    let _ = waiter
                        .reply
                        .send(Err(ChatError::not_ready("Shared MCP server stopped")));
                }
            }
            EntryState::Running { backend, .. } => {
                self.enqueue_backend_shutdown(server_id.clone(), backend);
            }
            EntryState::Failed { .. } => {}
        }
    }

    fn stop_entry_keep_leases_bg(&mut self, server_id: &McpServerId) {
        let Some(entry) = self.entries.get_mut(server_id) else {
            return;
        };

        entry.generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        entry.idle_armed = false;
        entry.idle_epoch = entry.idle_epoch.wrapping_add(1);

        let prev = mem::replace(
            &mut entry.state,
            EntryState::Failed {
                detail: String::new(),
            },
        );

        match prev {
            EntryState::Starting { waiters } => {
                for waiter in waiters {
                    let _ = waiter
                        .reply
                        .send(Err(ChatError::not_ready("Shared MCP server restarted")));
                }
            }
            EntryState::Running { backend, .. } => {
                self.enqueue_backend_shutdown(server_id.clone(), backend);
            }
            EntryState::Failed { .. } => {}
        }
    }

    async fn shutdown_all(&mut self) {
        let entries: Vec<ManagedEntry> = mem::take(&mut self.entries).into_values().collect();

        self.chat_leases.clear();

        let pending_terms: Vec<JoinHandle<()>> =
            mem::take(&mut self.terminating).into_values().collect();

        for entry in entries {
            match entry.state {
                EntryState::Starting { waiters } => {
                    for waiter in waiters {
                        let _ = waiter.reply.send(Err(ChatError::not_ready(
                            "Shared MCP service shutting down",
                        )));
                    }
                }
                EntryState::Running { backend, .. } => {
                    shutdown_backend(self.gateway.as_ref(), backend).await;
                }
                EntryState::Failed { .. } => {}
            }
        }

        for handle in pending_terms {
            let _ = handle.await;
        }

        if let Some(gw) = self.gateway.take() {
            gw.shutdown().await;
        }

        self.publish_snapshot();
    }

    fn publish_snapshot(&self) {
        let next: Vec<SharedMcpStatus> = self
            .entries
            .values()
            .map(|entry| match &entry.state {
                EntryState::Starting { .. } => SharedMcpStatus {
                    server_id: entry.server_id.clone(),
                    state: SharedMcpState::Starting,
                    endpoint_url: None,
                    active_sessions: entry.active_chats.len(),
                    detail: None,
                },
                EntryState::Running {
                    endpoint_url,
                    state_type,
                    detail,
                    ..
                } => SharedMcpStatus {
                    server_id: entry.server_id.clone(),
                    state: *state_type,
                    endpoint_url: Some(endpoint_url.clone()),
                    active_sessions: entry.active_chats.len(),
                    detail: detail.clone(),
                },
                EntryState::Failed { detail } => SharedMcpStatus {
                    server_id: entry.server_id.clone(),
                    state: SharedMcpState::Failed,
                    endpoint_url: None,
                    active_sessions: entry.active_chats.len(),
                    detail: Some(detail.clone()),
                },
            })
            .collect();

        let current = self.snapshot_tx.borrow();

        if current.as_ref() != next.as_slice() {
            drop(current);

            self.snapshot_tx.send_replace(Arc::from(next));
        }
    }
}

async fn shutdown_backend(gateway: Option<&Arc<SharedMcpHttpGateway>>, backend: RunningBackend) {
    match backend {
        RunningBackend::HostedProcess(hosted) => hosted.shutdown().await,
        RunningBackend::ExternalReused => {}
        RunningBackend::StdioProxy { route_id, upstream } => {
            if let Some(gw) = gateway {
                gw.unregister_route(&route_id);
            }

            upstream.shutdown().await;
        }
    }
}
