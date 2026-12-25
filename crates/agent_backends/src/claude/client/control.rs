//! Claude Code control request/response protocol, permission bridging, and elicitation handling.

use std::mem;
use std::sync::Arc;

use nmd_agent_core::agent_client::{
    ClientEvent, PermissionDecision, QuestionDecision, UrlDecision,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::interaction_bridge::bridge_cancellable_interaction;
use nmd_agent_core::normalize_common::{ParsedMcpElicitation, parse_mcp_elicitation_request};
use nmd_protocol::chat::SlashCommandType;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use uuid::Uuid;

use super::{CONTROL_REQUEST_TIMEOUT, ClaudeClientCore};
use crate::claude::normalize::{
    build_ask_user_question_response_payload, build_claude_permission_prompt,
    build_claude_permission_response_payload, build_claude_question_elicitation_response,
    build_claude_url_elicitation_response, build_control_response_error,
    build_control_response_success, merge_claude_commands, parse_ask_user_question_prompt,
    parse_commands_list, parse_commands_list_with_kind,
};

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
    let Some(resp) = message.get("response").and_then(Value::as_object) else {
        return;
    };
    let Some(request_id) = resp.get("request_id").and_then(Value::as_str) else {
        return;
    };
    let Some(waiter) = core.lock().pending_control_requests.remove(request_id) else {
        return;
    };

    let subtype = resp.get("subtype").and_then(Value::as_str).unwrap_or("");

    if subtype == "error" {
        let err_msg = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Claude control request failed");
        let error_code = resp.get("error_code").and_then(Value::as_str);
        let resp_model = resp.get("model").and_then(Value::as_str);

        tracing::warn!(
            request_id,
            error = err_msg,
            error_code = ?error_code,
            model = ?resp_model,
            "Claude control_response returned error"
        );

        let _ = waiter.send(Err(ChatError::internal(err_msg)));
    } else {
        let body = resp.get("response").cloned().unwrap_or(Value::Null);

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
        .incoming_control_cancels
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
    let tool_name = request_obj
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let input = request_obj
        .get("input")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    let tool_use_id = request_obj
        .get("tool_use_id")
        .or_else(|| request_obj.get("toolUseID"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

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
            |guard| &mut guard.incoming_control_cancels,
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
    let suggestions = request_obj.get("permission_suggestions").cloned();
    let core_ref = Arc::clone(core);
    let reply_id = request_id.clone();

    bridge_cancellable_interaction(
        core,
        |guard| &mut guard.incoming_control_cancels,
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
                |guard| &mut guard.incoming_control_cancels,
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
                |guard| &mut guard.incoming_control_cancels,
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

pub(super) fn fail_pending_state(core: &Arc<Mutex<ClaudeClientCore>>, reason: &str) {
    let (waiters, active_turn) = {
        let mut guard = core.lock();
        guard.incoming_control_cancels.cancel_all();
        (
            mem::take(&mut guard.pending_control_requests),
            guard.active_turn.take(),
        )
    };

    for (_, waiter) in waiters {
        let _ = waiter.send(Err(ChatError::not_ready(reason)));
    }

    if let Some(mut turn) = active_turn {
        if let Some(token) = turn.write_cancel.take() {
            let _ = token.cancel();
        }
        if let Some(responder) = turn.responder.take() {
            let _ = responder.send(Err(ChatError::not_ready(reason)));
        }
    }
}
