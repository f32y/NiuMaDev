//! Reserved extension interfaces for isolated git-worktree worker delegation, external IM
//! connectors, and read-only / reply-only autonomous maintenance jobs.

use nmd_base::id::{BotId, ChatId, WorkspaceId};
use nmd_chat::agent_client::BoxFuture;
use nmd_protocol::bot::BotSessionMode;
use serde::{Deserialize, Serialize};

use crate::error::{BotError, BotResult};

/// Specification for delegating coding work to an isolated repository worktree worker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotWorkerSpec {
    pub repo_workspace_id: WorkspaceId,
    pub task_title: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_prefix: Option<String>,
}

/// Handle referencing a dispatched repository worker session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotWorkerHandle {
    pub dispatch_id: String,
    pub worker_chat_id: ChatId,
    pub worktree_path: String,
}

/// Trait for launching and steering isolated coding workers on behalf of a Bot.
pub trait BotWorkerDispatcher: Send + Sync + 'static {
    fn dispatch_worktree_worker<'a>(
        &'a self,
        bot_id: &'a BotId,
        spec: BotWorkerSpec,
    ) -> BoxFuture<'a, BotResult<BotWorkerHandle>>;

    fn send_to_worker<'a>(
        &'a self,
        dispatch_id: &'a str,
        message: String,
    ) -> BoxFuture<'a, BotResult<()>>;

    fn cancel_worker<'a>(&'a self, dispatch_id: &'a str) -> BoxFuture<'a, BotResult<()>>;
}

/// Default placeholder dispatcher returned when worktree worker delegation is not enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopBotWorkerDispatcher;

impl BotWorkerDispatcher for NoopBotWorkerDispatcher {
    fn dispatch_worktree_worker<'a>(
        &'a self,
        _bot_id: &'a BotId,
        _spec: BotWorkerSpec,
    ) -> BoxFuture<'a, BotResult<BotWorkerHandle>> {
        Box::pin(async {
            Err(BotError::InvalidInput(
                "Worktree worker delegation is not configured".to_string(),
            ))
        })
    }

    fn send_to_worker<'a>(
        &'a self,
        _dispatch_id: &'a str,
        _message: String,
    ) -> BoxFuture<'a, BotResult<()>> {
        Box::pin(async {
            Err(BotError::InvalidInput(
                "Worktree worker delegation is not configured".to_string(),
            ))
        })
    }

    fn cancel_worker<'a>(&'a self, _dispatch_id: &'a str) -> BoxFuture<'a, BotResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// External conversation identifier bridged to a local Bot chat session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalThreadAddress {
    pub source: String,
    pub external_id: String,
}

/// Normalized inbound message delivered by an external IM connector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InboundExternalMessage {
    pub message_id: String,
    pub thread: ExternalThreadAddress,
    pub sender_name: String,
    pub text: String,
    pub received_at_ms: u64,
}

/// Normalized outbound reply sent back through an external IM connector.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboundExternalMessage {
    pub thread: ExternalThreadAddress,
    pub reply_to_message_id: Option<String>,
    pub text: String,
}

/// Trait implemented by external messaging connectors (Lark, Telegram, Slack, Discord).
pub trait ExternalConnector: Send + Sync + 'static {
    fn source_name(&self) -> &'static str;

    fn send_reply<'a>(&'a self, message: OutboundExternalMessage) -> BoxFuture<'a, BotResult<()>>;
}

/// Trait mapping external conversation threads to persistent Bot `ChatId`s with idempotent receipts.
pub trait ExternalConversationRouter: Send + Sync + 'static {
    fn resolve_or_create_chat<'a>(
        &'a self,
        bot_id: &'a BotId,
        thread: &'a ExternalThreadAddress,
    ) -> BoxFuture<'a, BotResult<ChatId>>;

    fn record_inbound_receipt<'a>(
        &'a self,
        thread: &'a ExternalThreadAddress,
        message_id: &'a str,
    ) -> BoxFuture<'a, BotResult<bool>>;
}

/// Maintenance routines built atop `BotSessionMode::{ReadOnly, ReplyOnly}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotMaintenanceType {
    LookAround,
    MemoryTidyUp,
}

impl BotMaintenanceType {
    pub const fn session_mode(self) -> BotSessionMode {
        match self {
            Self::LookAround => BotSessionMode::ReadOnly,
            Self::MemoryTidyUp => BotSessionMode::ReplyOnly,
        }
    }
}

/// Trait for executing periodic read-only checks and reply-only memory tidy-ups.
pub trait BotBackgroundMaintenance: Send + Sync + 'static {
    fn run_maintenance<'a>(
        &'a self,
        bot_id: &'a BotId,
        maintenance_type: BotMaintenanceType,
    ) -> BoxFuture<'a, BotResult<()>>;
}

/// Default no-op maintenance runner used when autonomous background maintenance is disabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopBotBackgroundMaintenance;

impl BotBackgroundMaintenance for NoopBotBackgroundMaintenance {
    fn run_maintenance<'a>(
        &'a self,
        _bot_id: &'a BotId,
        _maintenance_type: BotMaintenanceType,
    ) -> BoxFuture<'a, BotResult<()>> {
        Box::pin(async { Ok(()) })
    }
}
