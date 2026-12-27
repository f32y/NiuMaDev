//! Claude Code control request/response protocol, permission bridging, and elicitation handling.

use std::mem;
use std::sync::Arc;

use nmd_agent_core::agent_client::{
    ClientEvent, PermissionDecision, QuestionDecision, UrlDecision,
};
use nmd_agent_core::client_lifecycle::settle_disconnect;
use nmd_agent_core::error::ChatError;
use nmd_agent_core::interaction_bridge::bridge_cancellable_interaction;
use nmd_agent_core::json_serde::{default_on_error, parse_map_ref, parse_value_ref};
use nmd_agent_core::normalize_common::{ParsedMcpElicitation, parse_mcp_elicitation_request};
use nmd_agent_core::stdio_transport::{StdioIncoming, StdioLineTransport};
use nmd_protocol::chat::SlashCommandType;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use uuid::Uuid;

use crate::claude::client::{CONTROL_REQUEST_TIMEOUT, ClaudeClientCore};
use crate::claude::normalize::{
    build_ask_user_question_response_payload, build_claude_permission_prompt,
    build_claude_permission_response_payload, build_claude_question_elicitation_response,
    build_claude_url_elicitation_response, build_control_response_error,
    build_control_response_success, merge_claude_commands, parse_ask_user_question_prompt,
    parse_commands_list, parse_commands_list_with_kind,
};

#[derive(Default, Deserialize)]
#[serde(default)]
struct ControlResponseFrameDto {
    #[serde(rename = "type")]
    msg_type: Option<String>,
    #[serde(deserialize_with = "default_on_error")]
    response: Option<ControlResponsePayloadDto>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ControlResponsePayloadDto {
    request_id: Option<String>,
    subtype: Option<String>,
    error: Option<String>,
    error_code: Option<String>,
    model: Option<String>,
    response: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CanUseToolRequestDto {
    tool_name: Option<String>,
    input: Option<Value>,
    #[serde(alias = "toolUseID")]
    tool_use_id: Option<String>,
    permission_suggestions: Option<Value>,
}

/// Sends a single standalone Claude `control_request` over an ephemeral stdio transport and waits
/// for the matching `control_response` frame.
pub async fn send_ephemeral_control_request(
    transport: &StdioLineTransport,
    incoming_rx: &mut mpsc::Receiver<StdioIncoming>,
    request_id: &str,
    request_body: Value,
) -> Result<Value, ChatError> {
    let payload = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request_body,
    });
    let encoded = serde_json::to_string(&payload)?;
    transport.write_line(&encoded).await?;

    while let Some(frame) = incoming_rx.recv().await {
        match frame {
            StdioIncoming::Line(line) => {
                let Ok(parsed) = serde_json::from_str::<ControlResponseFrameDto>(&line) else {
                    continue;
                };
                if parsed.msg_type.as_deref() != Some("control_response") {
                    continue;
                }
                let Some(resp) = parsed.response else {
                    continue;
                };
                if resp.request_id.as_deref() != Some(request_id) {
                    continue;
                }
                if resp.subtype.as_deref() == Some("error") {
                    let msg = resp
                        .error
                        .as_deref()
                        .unwrap_or("Claude control request failed");
                    return Err(ChatError::internal(msg));
                }

                return Ok(resp.response.unwrap_or(Value::Null));
            }
            StdioIncoming::OversizedFrame { .. } => continue,
            StdioIncoming::Closed { error } => {
                let reason = error.unwrap_or_else(|| "EOF".to_string());
                return Err(ChatError::not_ready(format!(
                    "Claude control process exited before responding: {reason}"
                )));
            }
        }
    }

    Err(ChatError::not_ready(
        "Claude control stream closed before responding",
    ))
}

pub(super) async fn send_claude_control_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    request_body: Value,
) -> Result<Value, ChatError> {
    let request_id = format!("ctrl_{}", Uuid::new_v4().simple());
    let (tx, rx) = oneshot::channel();

    let transport = {
        let mut guard = core.lock();

        let Some(transport) = guard.transport.clone() else {
            return Err(ChatError::not_ready("Claude process is not running"));
        };

        guard
            .pending_control_requests
            .insert(request_id.clone(), tx);

        transport
    };

    let payload = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request_body,
    });
    let encoded = serde_json::to_string(&payload)?;

    if let Err(error) = transport.write_line(&encoded).await {
        core.lock().pending_control_requests.remove(&request_id);
        return Err(error);
    }

    match timeout(CONTROL_REQUEST_TIMEOUT, rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(ChatError::not_ready(
            "Claude process exited before answering control request",
        )),
        Err(_) => {
            core.lock().pending_control_requests.remove(&request_id);
            Err(ChatError::internal(
                "Timed out waiting for Claude control response",
            ))
        }
    }
}

pub(super) fn handle_control_response(core: &Arc<Mutex<ClaudeClientCore>>, message: &Value) {
    let Some(frame) = parse_value_ref::<ControlResponseFrameDto>(message) else {
        return;
    };
    if frame
        .msg_type
        .as_deref()
        .is_some_and(|ty| ty != "control_response")
    {
        return;
    }
    let Some(resp) = frame.response else {
        return;
    };
    let Some(request_id) = resp.request_id.as_deref() else {
        return;
    };
    let Some(waiter) = core.lock().pending_control_requests.remove(request_id) else {
        return;
    };

    if resp.subtype.as_deref() == Some("error") {
        let err_msg = resp
            .error
            .as_deref()
            .unwrap_or("Claude control request failed");

        tracing::warn!(
            request_id,
            error = err_msg,
            error_code = ?resp.error_code.as_deref(),
            model = ?resp.model.as_deref(),
            "Claude control_response returned error"
        );

        let _ = waiter.send(Err(ChatError::internal(err_msg)));
    } else {
        let body = resp.response.unwrap_or(Value::Null);

        let init_commands = parse_commands_list(body.get("commands"));
        let init_skills =
            parse_commands_list_with_kind(body.get("skills"), SlashCommandType::Skill);

        // Cache initialize command metadata in the pump loop before reading the next stdout
        // line so a back-to-back `system/init` frame cannot race ahead with name-only entries.
        if !init_commands.is_empty() || !init_skills.is_empty() {
            let mut guard = core.lock();
            let with_cmds = merge_claude_commands(&guard.known_commands, &init_commands);
            guard.known_commands = merge_claude_commands(&with_cmds, &init_skills);
        }

        let _ = waiter.send(Ok(body));
    }
}

pub(super) fn handle_control_cancel_request(core: &Arc<Mutex<ClaudeClientCore>>, message: &Value) {
    let Some(request_id) = message.get("request_id").and_then(Value::as_str) else {
        return;
    };

    core.lock()
        .session
        .pending_interactions
        .cancel(&request_id.to_string());
}

pub(super) fn handle_incoming_control_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    message: &Value,
) {
    let Some(request_id) = message
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
    else {
        return;
    };
    let Some(request_obj) = message.get("request").and_then(Value::as_object) else {
        send_control_reply_async(
            core,
            build_control_response_error(&request_id, "Malformed control_request payload"),
        );
        return;
    };

    let subtype = request_obj
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("");

    match subtype {
        "can_use_tool" => {
            handle_can_use_tool_request(core, events_tx, request_id, request_obj);
        }
        "elicitation" => {
            handle_elicitation_control_request(core, events_tx, request_id, request_obj);
        }
        other => {
            send_control_reply_async(
                core,
                build_control_response_error(
                    &request_id,
                    &format!("Unsupported control request subtype: {other}"),
                ),
            );
        }
    }
}

pub(super) fn handle_can_use_tool_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    request_id: String,
    request_obj: &Map<String, Value>,
) {
    let dto = parse_map_ref::<CanUseToolRequestDto>(request_obj).unwrap_or_default();
    let tool_name = dto.tool_name.as_deref().unwrap_or("tool");
    let input = dto.input.unwrap_or_else(|| Value::Object(Map::new()));
    let tool_use_id = dto.tool_use_id.unwrap_or_default();

    let attributed_subagent = core
        .lock()
        .subagents
        .resolve_control_request_subagent(request_obj, &tool_use_id);

    if tool_name == "AskUserQuestion" {
        let Some((mut prompt, specs)) = parse_ask_user_question_prompt(&input, &tool_use_id) else {
            let deny = json!({
                "behavior": "deny",
                "message": "Invalid AskUserQuestion payload.",
                "toolUseID": tool_use_id,
            });
            send_control_reply_async(core, build_control_response_success(&request_id, deny));

            return;
        };

        prompt.subagent_id = attributed_subagent;
        let core_ref = Arc::clone(core);
        let reply_id = request_id.clone();

        bridge_cancellable_interaction(
            core,
            |guard| &mut guard.session.pending_interactions,
            request_id,
            events_tx,
            |responder| ClientEvent::QuestionRequested { prompt, responder },
            QuestionDecision::Cancelled,
            move |decision| {
                let payload = build_ask_user_question_response_payload(
                    decision,
                    &input,
                    &specs,
                    &tool_use_id,
                );

                send_control_reply_async(
                    &core_ref,
                    build_control_response_success(&reply_id, payload),
                );
            },
        );

        return;
    }

    let mut prompt = build_claude_permission_prompt(tool_name, &input, request_obj, &tool_use_id);
    prompt.subagent_id = attributed_subagent;
    let suggestions = dto.permission_suggestions;
    let core_ref = Arc::clone(core);
    let reply_id = request_id.clone();

    bridge_cancellable_interaction(
        core,
        |guard| &mut guard.session.pending_interactions,
        request_id,
        events_tx,
        |responder| ClientEvent::PermissionRequested { prompt, responder },
        PermissionDecision::Cancelled,
        move |decision| {
            let payload = build_claude_permission_response_payload(
                decision,
                &input,
                suggestions.as_ref(),
                &tool_use_id,
            );

            send_control_reply_async(
                &core_ref,
                build_control_response_success(&reply_id, payload),
            );
        },
    );
}

pub(super) fn handle_elicitation_control_request(
    core: &Arc<Mutex<ClaudeClientCore>>,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    request_id: String,
    request_obj: &Map<String, Value>,
) {
    let attributed_subagent = core
        .lock()
        .subagents
        .resolve_control_request_subagent(request_obj, "");

    match parse_mcp_elicitation_request(request_obj) {
        ParsedMcpElicitation::Form(mut prompt) => {
            prompt.subagent_id = attributed_subagent;
            let core_ref = Arc::clone(core);
            let reply_id = request_id.clone();

            bridge_cancellable_interaction(
                core,
                |guard| &mut guard.session.pending_interactions,
                request_id,
                events_tx,
                |responder| ClientEvent::QuestionRequested { prompt, responder },
                QuestionDecision::Cancelled,
                move |decision| {
                    let payload = build_claude_question_elicitation_response(decision);
                    send_control_reply_async(
                        &core_ref,
                        build_control_response_success(&reply_id, payload),
                    );
                },
            );
        }
        ParsedMcpElicitation::Url(mut prompt) => {
            prompt.subagent_id = attributed_subagent;
            let core_ref = Arc::clone(core);
            let reply_id = request_id.clone();

            bridge_cancellable_interaction(
                core,
                |guard| &mut guard.session.pending_interactions,
                request_id,
                events_tx,
                |responder| ClientEvent::UrlRequested { prompt, responder },
                UrlDecision::Cancelled,
                move |decision| {
                    let payload = build_claude_url_elicitation_response(decision);
                    send_control_reply_async(
                        &core_ref,
                        build_control_response_success(&reply_id, payload),
                    );
                },
            );
        }
        ParsedMcpElicitation::Unsupported => {
            send_control_reply_async(
                core,
                build_control_response_success(&request_id, json!({ "action": "decline" })),
            );
        }
    }
}

pub(super) fn send_control_reply_async(core: &Arc<Mutex<ClaudeClientCore>>, payload: Value) {
    let transport = core.lock().transport.clone();

    let Some(transport) = transport else {
        return;
    };
    let Ok(encoded) = serde_json::to_string(&payload) else {
        return;
    };

    let _ = transport.enqueue_line(&encoded);
}

pub(super) fn settle_claude_disconnect(
    core: &Arc<Mutex<ClaudeClientCore>>,
    reason: String,
    events_tx: Option<&mpsc::UnboundedSender<ClientEvent>>,
) {
    let (waiters, mut active_turn, should_emit) = {
        let mut guard = core.lock();
        let (active_turn, should_emit) = guard.session.prepare_disconnect();

        (
            mem::take(&mut guard.pending_control_requests),
            active_turn,
            should_emit,
        )
    };

    for (_, waiter) in waiters {
        let _ = waiter.send(Err(ChatError::not_ready(&reason)));
    }

    if let Some(turn) = active_turn.as_mut()
        && let Some(token) = turn.meta.write_cancel.take()
    {
        let _ = token.cancel();
    }

    if let Some(tx) = events_tx {
        settle_disconnect(active_turn, should_emit, reason, tx);
    } else if let Some(turn) = active_turn {
        turn.finish_error(ChatError::not_ready(reason));
    }
}
