use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_chat::agent_client::{
    BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome, PromptOutcome,
    PromptStopReason, PromptSubmission, ToolCallUpdateData,
};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::AgentClientFactory;
use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
use nmd_protocol::chat::{
    SlashCommand, SubagentStopOutcome, ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType,
    ToolLocation,
};
use nmd_storage::mcp::McpServerConfig;
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;

pub(super) struct MockStreamingClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
}

impl TestAgentClient for MockStreamingClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();

        Box::pin(async move {
            let _ = tx.send(ClientEvent::ThoughtTextDelta {
                delta: "Analyzing repository layout".to_string(),
            });
            let tool_id = ToolCallId::from("tc-edit-1");

            let _ = tx.send(ClientEvent::ToolCallStarted {
                tool_call_id: tool_id.clone(),
                name: "edit_file".to_string(),
                title: "Edit src/lib.rs".to_string(),
                tool_kind: ToolCallType::Edit,
                status: ToolCallStatus::InProgress,
                locations: vec![ToolLocation {
                    path: "src/lib.rs".to_string(),
                    line: Some(1),
                }],
                input_text: None,
            });

            let _ = tx.send(ClientEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id: tool_id,
                status: Some(ToolCallStatus::Completed),
                diffs: vec![ToolDiff {
                    path: "src/lib.rs".to_string(),
                    old_text: Some("pub fn old() {}\n".to_string()),
                    new_text: "pub fn updated() {}\npub fn added() {}\n".to_string(),
                    change_type: Some(ToolDiffChangeType::Edited),
                    truncated: None,
                    precomputed: None,
                }],
                output_text: Some("Applied edit".to_string()),
                exit_code: Some(0),
                ..ToolCallUpdateData::default()
            }));

            let _ = tx.send(ClientEvent::AssistantTextDelta {
                delta: "Done updating `src/lib.rs`.".to_string(),
            });
            sleep(Duration::from_millis(15)).await;

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

pub(super) fn mock_streaming_factory() -> Arc<dyn AgentClientFactory> {
    simple_client_factory(|events_tx| MockStreamingClient { events_tx })
}

pub(super) struct MockCaptureClient {
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    captured: Arc<Mutex<Vec<PromptSubmission>>>,
}

impl TestAgentClient for MockCaptureClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("CaptureMock".to_string()),
                agent_version: Some("1.0".to_string()),
                capabilities: ClientCapabilities {
                    supports_images: true,
                    ..ClientCapabilities::default()
                },
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async {
            Ok(ChatSessionStart {
                external_chat_id: ExternalChatId::from("ext-capture-1"),
                config_options: Vec::new(),
                commands: vec![
                    SlashCommand::command("review", "Review current changes"),
                    SlashCommand::command("compact", "Summarize conversation context"),
                ],
            })
        })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let tx = self.events_tx.clone();
        let captured = Arc::clone(&self.captured);

        Box::pin(async move {
            let reply = format!("Reply to: {}", submission.text);
            captured.lock().push(submission);
            let _ = tx.send(ClientEvent::AssistantTextDelta { delta: reply });
            sleep(Duration::from_millis(15)).await;

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }
}

pub(super) fn mock_capture_factory(
    captured: Arc<Mutex<Vec<PromptSubmission>>>,
) -> Arc<dyn AgentClientFactory> {
    simple_client_factory(move |events_tx| MockCaptureClient {
        events_tx,
        captured: Arc::clone(&captured),
    })
}

pub(super) const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

pub(super) struct ScriptedSubagentState {
    pub(super) events_tx: Mutex<Option<mpsc::UnboundedSender<ClientEvent>>>,
    pub(super) turn_release: Mutex<Option<oneshot::Sender<()>>>,
    pub(super) stopped_subagents: Mutex<Vec<SubagentId>>,
}

pub(super) struct ScriptedSubagentClient {
    pub(super) state: Arc<ScriptedSubagentState>,
}

impl TestAgentClient for ScriptedSubagentClient {
    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _prompt: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            let (release_tx, release_rx) = oneshot::channel();
            *state.turn_release.lock() = Some(release_tx);
            let _ = release_rx.await;

            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        let state = Arc::clone(&self.state);

        Box::pin(async move {
            if let Some(tx) = state.turn_release.lock().take() {
                let _ = tx.send(());
            }
            Ok(())
        })
    }

    fn stop_subagent(
        &self,
        _external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            state.stopped_subagents.lock().push(subagent_id);
            Ok(SubagentStopOutcome::Stopped)
        })
    }
}
