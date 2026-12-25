//! Single-owner Tokio actor managing shared/hosted local HTTP MCP servers and Stdio-to-HTTP
//! proxies across concurrent chat sessions.

mod actor;
mod gateway;
mod launcher;
mod stdio_proxy;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::error::ChatError;
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess};
use nmd_base::id::{ChatId, McpServerId};
use nmd_storage::mcp::{McpServerConfig, McpSharedIdleShutdown};
use tokio::process::ChildStdin;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use self::stdio_proxy::StdioMcpUpstream;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SharedMcpState {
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
    pub state: SharedMcpState,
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

pub(super) enum SharedMcpCommand {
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

pub(super) enum ActorInternalEvent {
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

pub(super) struct HostedHttpInstance {
    pub(super) process: Arc<ManagedProcess>,
    pub(super) _stdin: ChildStdin,
    pub(super) stdout_task: JoinHandle<()>,
}

impl HostedHttpInstance {
    pub(super) async fn shutdown(self) {
        self.stdout_task.abort();
        drop(self._stdin);
        self.process.terminate(DEFAULT_TERMINATE_GRACE).await;
    }
}

pub(super) enum RunningBackend {
    HostedProcess(HostedHttpInstance),
    ExternalReused,
    StdioProxy {
        route_id: String,
        upstream: Arc<StdioMcpUpstream>,
    },
}

pub(super) struct StartedInstance {
    pub(super) resolved_config: McpServerConfig,
    pub(super) endpoint_url: String,
    pub(super) state_type: SharedMcpState,
    pub(super) detail: Option<String>,
    pub(super) backend: RunningBackend,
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
                state: SharedMcpState::Running,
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
        actor::run_shared_mcp_actor(
            self.cmd_rx,
            self.snapshot_tx,
            self.initial_idle_shutdown,
            self.idle_duration_override,
        )
        .await;
    }
}
