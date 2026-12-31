//! Broadcast event bus types for host-level state changes and mobile attention triggers.

use nmd_base::id::{ChatId, WorkspaceId};
use nmd_protocol::chat::TurnOutcome;
use nmd_protocol::provider::ProviderStatusSnapshot;
use nmd_protocol::quota::ProviderQuotaSnapshot;
use nmd_protocol::remote::RemotePushType;
use tokio::sync::broadcast;

const HOST_EVENT_CAPACITY: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostAttentionType {
    TurnFinished,
    TurnFailed,
    ApprovalNeeded,
    QuestionAsked,
    ArtifactReviewNeeded,
}

impl From<HostAttentionType> for RemotePushType {
    fn from(value: HostAttentionType) -> Self {
        match value {
            HostAttentionType::TurnFinished => Self::TurnFinished,
            HostAttentionType::TurnFailed => Self::TurnFailed,
            HostAttentionType::ApprovalNeeded => Self::ApprovalNeeded,
            HostAttentionType::QuestionAsked => Self::QuestionAsked,
            HostAttentionType::ArtifactReviewNeeded => Self::ArtifactReviewNeeded,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostAttentionEvent {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub chat_title: String,
    pub ty: HostAttentionType,
    pub title: String,
    pub body: String,
    pub at_ms: u64,
}

#[derive(Clone, Debug)]
pub enum HostEvent {
    WorkspacesChanged,
    ProvidersChanged,
    ProviderStatus(Box<ProviderStatusSnapshot>),
    ProviderQuotas(Vec<ProviderQuotaSnapshot>),
    ChatSummaryChanged {
        chat_id: ChatId,
    },
    ChatDeleted {
        chat_id: ChatId,
    },
    TurnSettled {
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        outcome: TurnOutcome,
        assistant_text: String,
        correlation_id: Option<String>,
    },
    Attention(Box<HostAttentionEvent>),
}

/// Thread-safe broadcast channel publishing host-level updates to desktop and remote observers.
#[derive(Clone, Debug)]
pub struct HostEventBus {
    tx: broadcast::Sender<HostEvent>,
}

impl Default for HostEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl HostEventBus {
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(HOST_EVENT_CAPACITY);
        Self { tx }
    }

    pub fn emit(&self, event: HostEvent) {
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HostEvent> {
        self.tx.subscribe()
    }
}
