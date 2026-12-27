pub(super) use nmd_protocol::fixtures::TINY_PNG;

use std::sync::Arc;
use std::time::Duration;

use nmd_base::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_chat::agent_client::{
    BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, OpenSessionMode, PromptOutcome,
    PromptStopReason, PromptSubmission, SharedAgentClient, ToolCallNormalizedMeta,
    ToolCallUpdateData, TranscriptEvent,
};
use nmd_chat::error::ChatError;
use nmd_chat::runtime::AgentClientFactory;
use nmd_chat::test_support::{
    ScriptedAgentClient, ScriptedAgentFactoryExt, TestAgentClient, TurnScript, fn_client_factory,
};
use nmd_protocol::chat::{
    ChatConfigOption, SlashCommand, SubagentStopOutcome, ToolCallStatus, ToolCallType, ToolDiff,
    ToolDiffChangeType, ToolLocation,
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

pub(super) struct RecordingClientSpec {
    pub(super) external_chat_id: &'static str,
    pub(super) capabilities: ClientCapabilities,
    pub(super) initial_options: Vec<ChatConfigOption>,
    pub(super) call_log: Arc<Mutex<Vec<String>>>,
    pub(super) reply_text: &'static str,
    pub(super) emit_config_updates: bool,
    pub(super) reject_non_start_open: bool,
    pub(super) turn_release: Option<Arc<Mutex<Option<oneshot::Receiver<()>>>>>,
}

/// Builds a factory that spawns a fresh `ScriptedAgentClient` per spawn, logging `set_mode`,
/// `set_config`, and `send_prompt` calls in order while maintaining per-spawn option state.
pub(super) fn recording_option_client_factory(
    spec: RecordingClientSpec,
) -> Arc<dyn AgentClientFactory> {
    let spec = Arc::new(spec);

    fn_client_factory(move |_request| {
        let s = Arc::clone(&spec);
        let log_mode = Arc::clone(&s.call_log);
        let log_cfg = Arc::clone(&s.call_log);
        let log_prompt = Arc::clone(&s.call_log);
        let emit_cfg_mode = s.emit_config_updates;
        let emit_cfg_opt = s.emit_config_updates;
        let reply_text = s.reply_text;
        let turn_release = s.turn_release.clone();

        let mut builder = ScriptedAgentClient::builder()
            .external_chat_id(s.external_chat_id)
            .capabilities(s.capabilities.clone())
            .config_options(s.initial_options.clone())
            .on_set_mode(move |mode_id, options, tx| {
                log_mode.lock().push(format!("set_mode:{mode_id}"));

                for opt in options.iter_mut() {
                    if opt.id == "mode" {
                        opt.current_value = mode_id.clone();
                    }
                }

                if let Some(tx) = tx {
                    let _ = tx.send(ClientEvent::ModeChanged { mode_id });

                    if emit_cfg_mode {
                        let _ = tx.send(ClientEvent::ConfigOptionsUpdated(options.clone()));
                    }
                }

                Ok(())
            })
            .on_set_config_option_with_events(move |config_id, value, options, tx| {
                log_cfg
                    .lock()
                    .push(format!("set_config:{config_id}={value}"));

                for opt in options.iter_mut() {
                    if opt.id == config_id {
                        opt.current_value = value.clone();
                    }
                }

                let snapshot = options.clone();

                if emit_cfg_opt && let Some(tx) = tx {
                    let _ = tx.send(ClientEvent::ConfigOptionsUpdated(snapshot.clone()));
                }

                Ok(snapshot)
            })
            .default_turn(move |_sub| {
                let log_prompt = Arc::clone(&log_prompt);
                let turn_release = turn_release.clone();

                TurnScript::custom(move |submission, tx| {
                    let log_prompt = Arc::clone(&log_prompt);
                    let release_rx = turn_release.as_ref().and_then(|slot| slot.lock().take());

                    async move {
                        log_prompt
                            .lock()
                            .push(format!("send_prompt:{}", submission.text));
                        let _ = tx.send(ClientEvent::main_transcript(
                            TranscriptEvent::AssistantTextDelta(reply_text.to_string()),
                        ));

                        if let Some(rx) = release_rx {
                            let _ = rx.await;
                        }

                        Ok(PromptOutcome {
                            stop_reason: PromptStopReason::EndTurn,
                            usage: None,
                        })
                    }
                })
            });

        if s.reject_non_start_open {
            let ext_id = s.external_chat_id;
            let initial_options = s.initial_options.clone();

            builder = builder.on_open_session(move |req| match req.mode {
                OpenSessionMode::Start => Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from(ext_id),
                    config_options: initial_options.clone(),
                    commands: Vec::new(),
                }),
                OpenSessionMode::Load(_) => Err(ChatError::unsupported("load not supported")),
                OpenSessionMode::Resume(_) => Err(ChatError::unsupported("resume not supported")),
                OpenSessionMode::Fork(_) => Err(ChatError::unsupported("fork not supported")),
            });
        }

        let (client, rx, _handle) = builder.build();

        Ok((Arc::new(client) as SharedAgentClient, rx))
    })
}
