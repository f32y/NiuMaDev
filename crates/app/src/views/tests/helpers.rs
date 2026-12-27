pub(super) use nmd_protocol::fixtures::TINY_PNG;

use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_chat::agent_client::{
    BoxFuture, ClientCapabilities, ClientEvent, PromptOutcome, PromptStopReason, PromptSubmission,
    ToolCallNormalizedMeta, ToolCallUpdateData, TranscriptEvent,
};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::AgentClientFactory;
use nmd_chat::test_support::{
    ScriptedAgentClient, ScriptedAgentFactoryExt, TestAgentClient, TurnScript,
};
use nmd_protocol::chat::{
    SlashCommand, SubagentStopOutcome, ToolCallStatus, ToolCallType, ToolDiff, ToolDiffChangeType,
    ToolLocation,
};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot};
use tokio::time::sleep;

pub(super) fn mock_streaming_factory() -> Arc<dyn AgentClientFactory> {
    let (factory, _handle) = ScriptedAgentClient::builder()
        .default_turn(|_sub| {
            TurnScript::custom(|_sub, tx| async move {
                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ThoughtTextDelta("Analyzing repository layout".to_string()),
                ));
                let tool_id = ToolCallId::from("tc-edit-1");

                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ToolCallStarted {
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
                        normalized: ToolCallNormalizedMeta::default(),
                    },
                ));

                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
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
                    }),
                ));

                let _ = tx.send(ClientEvent::main_transcript(
                    TranscriptEvent::AssistantTextDelta("Done updating `src/lib.rs`.".to_string()),
                ));
                sleep(Duration::from_millis(15)).await;

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        })
        .build_factory();

    factory
}

pub(super) fn mock_capture_factory(
    captured: Arc<Mutex<Vec<PromptSubmission>>>,
) -> Arc<dyn AgentClientFactory> {
    let (factory, _handle) = ScriptedAgentClient::builder()
        .external_chat_id("ext-capture-1")
        .capabilities(ClientCapabilities {
            supports_images: true,
            ..ClientCapabilities::default()
        })
        .commands(vec![
            SlashCommand::command("review", "Review current changes"),
            SlashCommand::command("compact", "Summarize conversation context"),
        ])
        .default_turn(move |_sub| {
            let captured = Arc::clone(&captured);

            TurnScript::custom(move |submission, tx| {
                let captured = Arc::clone(&captured);

                async move {
                    let reply = format!("Reply to: {}", submission.text);
                    captured.lock().push(submission);
                    let _ = tx.send(ClientEvent::main_transcript(
                        TranscriptEvent::AssistantTextDelta(reply),
                    ));
                    sleep(Duration::from_millis(15)).await;

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                }
            })
        })
        .build_factory();

    factory
}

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
