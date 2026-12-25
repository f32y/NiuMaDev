//! Unit and async integration tests for `ActiveChat`.

mod background_and_subagents;
mod permissions_and_artifacts;
mod queue_and_questions;
mod turn_and_streaming;

use nmd_protocol::chat::ChatBackendMeta;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::records::WorkspaceConfig;

use super::*;
use crate::agent_client::{BoxFuture, TurnCheckpointType};
use crate::test_support::TestAgentClient;

pub(super) fn test_workspace(id: &str, name: &str, root_path: String) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: name.to_string(),
        root_path,
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 0,
        updated_at_ms: 0,
    }
}

pub(super) fn test_chat_record(
    chat_id: &str,
    workspace_id: &str,
    provider_kind: ProviderType,
    external_chat_id: &str,
    cwd: String,
    title: &str,
) -> ChatRecord {
    ChatRecord {
        chat_id: ChatId::from(chat_id),
        workspace_id: WorkspaceId::from(workspace_id),
        provider_id: None,
        provider_type: provider_kind,
        external_chat_id: ExternalChatId::from(external_chat_id),
        cwd,
        title: title.to_string(),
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
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: 0,
        updated_at_ms: 0,
        last_activity_at_ms: None,
        archived_at_ms: None,
    }
}

pub(super) struct ImmediateReplyClient {
    pub(super) events_tx: mpsc::UnboundedSender<ClientEvent>,
}

impl TestAgentClient for ImmediateReplyClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let events_tx = self.events_tx.clone();

        Box::pin(async move {
            let _ = events_tx.send(ClientEvent::AssistantTextDelta {
                delta: format!("Reply: {}", submission.text),
            });
            let _ = events_tx.send(ClientEvent::TurnCheckpointRecorded {
                ty: TurnCheckpointType::AssistantMessage,
                id: format!("ckpt-{}", submission.text),
            });

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}
