//! Single-owner Tokio actor managing shared/hosted local HTTP MCP servers and Stdio-to-HTTP
//! proxies across concurrent chat sessions.

mod gateway;
mod stdio_proxy;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{io, mem};

use nmd_base::id::{ChatId, McpServerId};
use nmd_platform::login_env::{LoginShellEnv, set_env_key};
use nmd_platform::path::resolve_home_dir;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpServerScope, McpSharedIdleShutdown,
    McpTransportConfig,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use self::gateway::SharedMcpHttpGateway;
use self::stdio_proxy::{StdioMcpUpstream, append_stderr, format_stderr_tail};
use crate::builtin_mcp::generate_bearer_token;
use crate::error::ChatError;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use crate::workspace::extract_http_host_port;

const DEFAULT_HOSTED_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const EXTERNAL_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const HOSTED_POLL_INTERVAL: Duration = Duration::from_millis(100);
const PORT_PLACEHOLDER: &str = "${PORT}";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedMcpStatusType {
    Stopped,
    Starting,
    Running,
    ExternalRunning,
    Failed,
}

/// Runtime status snapshot for a managed/shared MCP server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedMcpStatus {
    pub server_id: McpServerId,
    pub state: SharedMcpStatusType,
    pub endpoint_url: Option<String>,
    pub active_sessions: usize,
    pub detail: Option<String>,
}

/// Lock-free client handle to the single-owner `SharedMcpActor`.
#[derive(Clone)]
pub struct SharedMcpService {
    cmd_tx: mpsc::UnboundedSender<SharedMcpCommand>,
    snapshot_rx: watch::Receiver<Arc<[SharedMcpStatus]>>,
}

/// One-time runner moved into `tokio::spawn` by `ChatRuntime::start_services()`.
pub struct SharedMcpActorRunner {
    cmd_rx: mpsc::UnboundedReceiver<SharedMcpCommand>,
    snapshot_tx: watch::Sender<Arc<[SharedMcpStatus]>>,
    initial_idle_shutdown: McpSharedIdleShutdown,
    idle_duration_override: Option<Duration>,
}

enum SharedMcpCommand {
    Ensure {
        chat_id: Option<ChatId>,
        server: Box<McpServerConfig>,
        cwd: Option<PathBuf>,
        reply: oneshot::Sender<Result<McpServerConfig, ChatError>>,
    },
    StopServer {
        server_id: McpServerId,
        reply: oneshot::Sender<()>,
    },
    RestartServer {
        server: Box<McpServerConfig>,
        cwd: Option<PathBuf>,
        reply: oneshot::Sender<Result<SharedMcpStatus, ChatError>>,
    },
    InvalidateServer {
        server_id: McpServerId,
    },
    ReleaseChat {
        chat_id: ChatId,
    },
    SetIdleShutdown {
        policy: McpSharedIdleShutdown,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

enum ActorInternalEvent {
    StartupFinished {
        server_id: McpServerId,
        generation: u64,
        outcome: Result<Box<StartedInstance>, String>,
    },
    ProcessExited {
        server_id: McpServerId,
        generation: u64,
        reason: String,
    },
    IdleTimerFired {
        server_id: McpServerId,
        generation: u64,
        idle_epoch: u64,
    },
}

struct HostedHttpInstance {
    process: Arc<ManagedProcess>,
    _stdin: ChildStdin,
    stdout_task: JoinHandle<()>,
}

impl HostedHttpInstance {
    async fn shutdown(self) {
        self.stdout_task.abort();

        drop(self._stdin);

        self.process.terminate(DEFAULT_TERMINATE_GRACE).await;
    }
}

enum RunningBackend {
    HostedProcess(HostedHttpInstance),
    ExternalReused,
    StdioProxy {
        route_id: String,
        upstream: Arc<StdioMcpUpstream>,
    },
}

struct StartedInstance {
    resolved_config: McpServerConfig,
    endpoint_url: String,
    state_type: SharedMcpStatusType,
    detail: Option<String>,
    backend: RunningBackend,
}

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
        state_type: SharedMcpStatusType,
        detail: Option<String>,
        backend: RunningBackend,
    },
    Failed {
        detail: String,
    },
}

impl SharedMcpService {
    pub fn channel(initial_idle_shutdown: McpSharedIdleShutdown) -> (Self, SharedMcpActorRunner) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(Arc::from([]));

        (
            Self {
                cmd_tx,
                snapshot_rx,
            },
            SharedMcpActorRunner {
                cmd_rx,
                snapshot_tx,
                initial_idle_shutdown,
                idle_duration_override: None,
            },
        )
    }

    pub fn statuses(&self) -> Arc<[SharedMcpStatus]> {
        Arc::clone(&*self.snapshot_rx.borrow())
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<[SharedMcpStatus]>> {
        self.snapshot_rx.clone()
    }

    /// Ensures a managed/shared MCP server is running and attaches a session lease for `chat_id`.
    pub async fn ensure_for_chat(
        &self,
        chat_id: ChatId,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
    ) -> Result<McpServerConfig, ChatError> {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.cmd_tx
            .send(SharedMcpCommand::Ensure {
                chat_id: Some(chat_id),
                server: Box::new(server),
                cwd,
                reply: reply_tx,
            })
            .map_err(|_| ChatError::not_ready("Shared MCP service is not running"))?;

        reply_rx
            .await
            .map_err(|_| ChatError::not_ready("Shared MCP service dropped request"))?
    }

    /// Manually starts a managed/shared MCP server (without a session lease, e.g. from Settings).
    pub async fn start_server(
        &self,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
    ) -> Result<SharedMcpStatus, ChatError> {
        let server_id = server.id.clone();
        let (reply_tx, reply_rx) = oneshot::channel();

        self.cmd_tx
            .send(SharedMcpCommand::Ensure {
                chat_id: None,
                server: Box::new(server),
                cwd,
                reply: reply_tx,
            })
            .map_err(|_| ChatError::not_ready("Shared MCP service is not running"))?;

        reply_rx
            .await
            .map_err(|_| ChatError::not_ready("Shared MCP service dropped request"))??;

        let snapshot = self.statuses();

        Ok(snapshot
            .iter()
            .find(|item| item.server_id == server_id)
            .cloned()
            .unwrap_or(SharedMcpStatus {
                server_id,
                state: SharedMcpStatusType::Running,
                endpoint_url: None,
                active_sessions: 0,
                detail: None,
            }))
    }

    pub async fn stop_server(&self, server_id: &McpServerId) {
        let (reply_tx, reply_rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(SharedMcpCommand::StopServer {
                server_id: server_id.clone(),
                reply: reply_tx,
            })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    pub async fn restart_server(
        &self,
        server: McpServerConfig,
        cwd: Option<PathBuf>,
    ) -> Result<SharedMcpStatus, ChatError> {
        let (reply_tx, reply_rx) = oneshot::channel();

        self.cmd_tx
            .send(SharedMcpCommand::RestartServer {
                server: Box::new(server),
                cwd,
                reply: reply_tx,
            })
            .map_err(|_| ChatError::not_ready("Shared MCP service is not running"))?;

        reply_rx
            .await
            .map_err(|_| ChatError::not_ready("Shared MCP service dropped request"))?
    }

    pub fn invalidate_server(&self, server_id: &McpServerId) {
        let _ = self.cmd_tx.send(SharedMcpCommand::InvalidateServer {
            server_id: server_id.clone(),
        });
    }

    pub fn release_chat(&self, chat_id: &ChatId) {
        let _ = self.cmd_tx.send(SharedMcpCommand::ReleaseChat {
            chat_id: chat_id.clone(),
        });
    }

    pub fn set_idle_shutdown(&self, policy: McpSharedIdleShutdown) {
        let _ = self
            .cmd_tx
            .send(SharedMcpCommand::SetIdleShutdown { policy });
    }

    pub async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();

        if self
            .cmd_tx
            .send(SharedMcpCommand::Shutdown { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}

impl SharedMcpActorRunner {
    #[cfg(test)]
    pub(crate) fn with_idle_duration_override(mut self, duration: Duration) -> Self {
        self.idle_duration_override = Some(duration);

        self
    }

    pub async fn run(self) {
        let (internal_tx, mut internal_rx) = mpsc::unbounded_channel();

        let mut actor = SharedMcpActor {
            snapshot_tx: self.snapshot_tx,
            internal_tx,
            idle_shutdown: self.initial_idle_shutdown,
            idle_duration_override: self.idle_duration_override,
            gateway: None,
            entries: BTreeMap::new(),
            chat_leases: HashMap::new(),
            terminating: HashMap::new(),
            next_generation: 1,
        };

        let mut cmd_rx = self.cmd_rx;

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
                                    state: SharedMcpStatusType::Running,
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

                        if still_alive && *state_type == SharedMcpStatusType::Running {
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
                    state: SharedMcpStatusType::Starting,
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
                    state: SharedMcpStatusType::Failed,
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

async fn start_shared_instance(
    server: McpServerConfig,
    cwd: Option<PathBuf>,
    gateway: Option<Arc<SharedMcpHttpGateway>>,
    generation: u64,
    internal_tx: mpsc::UnboundedSender<ActorInternalEvent>,
) -> Result<StartedInstance, String> {
    match &server.transport {
        McpTransportConfig::Stdio {
            command,
            args,
            env,
            share_via_http: true,
        } => {
            let gateway =
                gateway.ok_or_else(|| "Local HTTP MCP gateway unavailable".to_string())?;

            let server_id = server.id.clone();
            let exit_tx = internal_tx.clone();
            let exit_sid = server_id.clone();

            let upstream = StdioMcpUpstream::start(command, args, env, cwd, move |reason| {
                let _ = exit_tx.send(ActorInternalEvent::ProcessExited {
                    server_id: exit_sid,
                    generation,
                    reason,
                });
            })
            .await
            .map_err(|err| err.to_string())?;

            let token = generate_bearer_token().map_err(|err| err.to_string())?;
            let route_id = sanitize_route_id(server.id.as_str());

            let endpoint_url =
                gateway.register_route(route_id.clone(), token.clone(), Arc::clone(&upstream));

            let resolved_config = McpServerConfig {
                id: server.id.clone(),
                name: server.name.clone(),
                scope: server.scope,
                workspace_id: server.workspace_id.clone(),
                enabled: server.enabled,
                updated_at_ms: server.updated_at_ms,
                transport: McpTransportConfig::Http {
                    url: endpoint_url.clone(),
                    headers: vec![McpKeyValueEntry {
                        name: "Authorization".to_string(),
                        value: format!("Bearer {token}"),
                    }],
                    launch: None,
                },
            };

            info!(
                server_id = server.id.as_str(),
                server_name = %server.name,
                url = %endpoint_url,
                "started shared Stdio-to-HTTP MCP proxy"
            );

            Ok(StartedInstance {
                resolved_config,
                endpoint_url,
                state_type: SharedMcpStatusType::Running,
                detail: None,
                backend: RunningBackend::StdioProxy { route_id, upstream },
            })
        }
        McpTransportConfig::Http {
            url,
            headers,
            launch: Some(launch),
        } => {
            start_hosted_http_or_sse(
                &server,
                url,
                headers,
                launch,
                false,
                cwd,
                generation,
                internal_tx,
            )
            .await
        }
        McpTransportConfig::Sse {
            url,
            headers,
            launch: Some(launch),
        } => {
            start_hosted_http_or_sse(
                &server,
                url,
                headers,
                launch,
                true,
                cwd,
                generation,
                internal_tx,
            )
            .await
        }
        _ => Err("MCP server is not configured for shared/managed mode".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_hosted_http_or_sse(
    server: &McpServerConfig,
    raw_url: &str,
    headers: &[McpKeyValueEntry],
    launch: &McpManagedLaunch,
    is_sse: bool,
    cwd: Option<PathBuf>,
    generation: u64,
    internal_tx: mpsc::UnboundedSender<ActorInternalEvent>,
) -> Result<StartedInstance, String> {
    let uses_dynamic_port = raw_url.contains(PORT_PLACEHOLDER)
        || launch.args.iter().any(|arg| arg.contains(PORT_PLACEHOLDER));

    let (resolved_url, resolved_args) = if uses_dynamic_port {
        let port = allocate_loopback_port()
            .await
            .map_err(|err| format!("Failed allocating local port: {err}"))?;

        let port_str = port.to_string();

        (
            raw_url.replace(PORT_PLACEHOLDER, &port_str),
            launch
                .args
                .iter()
                .map(|arg| arg.replace(PORT_PLACEHOLDER, &port_str))
                .collect::<Vec<_>>(),
        )
    } else {
        (raw_url.to_string(), launch.args.clone())
    };

    let addr = extract_http_host_port(&resolved_url)
        .ok_or_else(|| format!("Could not resolve host:port from URL '{resolved_url}'"))?;

    // If a fixed port is already listening, reuse the existing external instance directly.
    if !uses_dynamic_port && is_tcp_reachable(&addr, EXTERNAL_PROBE_TIMEOUT).await {
        info!(
            server_id = server.id.as_str(),
            server_name = %server.name,
            url = %resolved_url,
            "reusing already-running external HTTP/SSE MCP server"
        );

        let resolved_config =
            build_resolved_http_config(server, resolved_url.clone(), headers, is_sse);

        return Ok(StartedInstance {
            resolved_config,
            endpoint_url: resolved_url,
            state_type: SharedMcpStatusType::ExternalRunning,
            detail: None,
            backend: RunningBackend::ExternalReused,
        });
    }

    let trimmed_cmd = launch.command.trim();

    if trimmed_cmd.is_empty() {
        return Err("Managed HTTP MCP server requires a non-empty launch command".to_string());
    }

    let mut env = LoginShellEnv::resolve_async().await;

    for entry in &launch.env {
        let name = entry.name.trim();

        if !name.is_empty() {
            set_env_key(&mut env, name.to_string(), entry.value.clone());
        }
    }

    let resolved_exe = LoginShellEnv::resolve_executable(trimmed_cmd, &env)
        .unwrap_or_else(|| PathBuf::from(trimmed_cmd));

    let (program, final_args) =
        LoginShellEnv::prepare_command_with_windows_shim(resolved_exe, resolved_args, &env);

    let (process, stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
        program,
        args: final_args,
        cwd,
        env,
        unset_env: Vec::new(),
        debug_log_path: None,
    })
    .map_err(|err| err.to_string())?;

    let process = Arc::new(process);

    // Drain stdout continuously so verbose HTTP MCP servers never hit SIGPIPE or full pipe buffers.
    let exit_tx = internal_tx.clone();
    let exit_sid = server.id.clone();
    let watch_proc = Arc::clone(&process);

    let stdout_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = [0u8; 4096];

        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }

        // Wait briefly for exit status to settle; report exit only once try_exit_status confirms termination.
        for delay in [Duration::from_millis(50), Duration::from_millis(200)] {
            sleep(delay).await;

            if let Some(status) = watch_proc.try_exit_status() {
                let stderr = format_stderr_tail(&watch_proc.recent_stderr());

                let reason = append_stderr(
                    format!("Managed HTTP MCP process exited ({status})"),
                    stderr,
                );

                let _ = exit_tx.send(ActorInternalEvent::ProcessExited {
                    server_id: exit_sid,
                    generation,
                    reason,
                });

                return;
            }
        }
    });

    // Wait for TCP readiness while failing fast if the child exits early.
    let deadline = Instant::now() + DEFAULT_HOSTED_STARTUP_TIMEOUT;

    loop {
        if let Some(status) = process.try_exit_status() {
            let stderr = format_stderr_tail(&process.recent_stderr());

            stdout_task.abort();
            process.terminate(DEFAULT_TERMINATE_GRACE).await;

            return Err(append_stderr(
                format!("Process exited before listening on {addr} ({status})"),
                stderr,
            ));
        }

        if is_tcp_reachable(&addr, Duration::from_millis(250)).await {
            break;
        }

        if Instant::now() >= deadline {
            let stderr = format_stderr_tail(&process.recent_stderr());

            stdout_task.abort();
            process.terminate(DEFAULT_TERMINATE_GRACE).await;

            return Err(append_stderr(
                format!("Timed out waiting for MCP server to listen on {addr}"),
                stderr,
            ));
        }

        sleep(HOSTED_POLL_INTERVAL).await;
    }

    info!(
        server_id = server.id.as_str(),
        server_name = %server.name,
        url = %resolved_url,
        "started managed external HTTP/SSE MCP server"
    );

    let resolved_config = build_resolved_http_config(server, resolved_url.clone(), headers, is_sse);

    Ok(StartedInstance {
        resolved_config,
        endpoint_url: resolved_url,
        state_type: SharedMcpStatusType::Running,
        detail: None,
        backend: RunningBackend::HostedProcess(HostedHttpInstance {
            process,
            _stdin: stdin,
            stdout_task,
        }),
    })
}

fn build_resolved_http_config(
    server: &McpServerConfig,
    url: String,
    headers: &[McpKeyValueEntry],
    is_sse: bool,
) -> McpServerConfig {
    let transport = if is_sse {
        McpTransportConfig::Sse {
            url,
            headers: headers.to_vec(),
            launch: None,
        }
    } else {
        McpTransportConfig::Http {
            url,
            headers: headers.to_vec(),
            launch: None,
        }
    };

    McpServerConfig {
        id: server.id.clone(),
        name: server.name.clone(),
        scope: server.scope,
        workspace_id: server.workspace_id.clone(),
        enabled: server.enabled,
        updated_at_ms: server.updated_at_ms,
        transport,
    }
}

async fn is_tcp_reachable(addr: &str, max_wait: Duration) -> bool {
    matches!(timeout(max_wait, TcpStream::connect(addr)).await, Ok(Ok(_)))
}

async fn allocate_loopback_port() -> io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    drop(listener);

    Ok(port)
}

fn resolve_effective_cwd(server: &McpServerConfig, cwd: Option<PathBuf>) -> Option<PathBuf> {
    match server.scope {
        McpServerScope::Workspace => cwd.or_else(resolve_home_dir),
        McpServerScope::Global => resolve_home_dir(),
    }
}

fn sanitize_route_id(server_id: &str) -> String {
    let cleaned: String = server_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();

    if cleaned.is_empty() {
        "mcp".to_string()
    } else {
        cleaned
    }
}

fn compute_shared_mcp_fingerprint(server: &McpServerConfig, cwd: Option<&PathBuf>) -> String {
    let mut hasher = Sha256::new();

    hasher.update(server.id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(server.name.as_bytes());
    hasher.update(b"\0");

    if let Some(dir) = cwd {
        hasher.update(dir.to_string_lossy().as_bytes());
    }

    hasher.update(b"\0");

    if let Ok(serialized) = serde_json::to_vec(&server.transport) {
        hasher.update(&serialized);
    }

    hex::encode(hasher.finalize())
}
