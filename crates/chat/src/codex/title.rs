use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout_at};

use crate::agent_client::{ClientEvent, provisional_title_from_prompt};
use crate::codex::pool::CodexSharedServer;

pub const CODEX_GENERATED_TITLE_CHARS: usize = 36;
const CODEX_TITLE_PROMPT_CHARS: usize = 2_000;
const CODEX_TITLE_GENERATION_TIMEOUT: Duration = Duration::from_secs(30);

struct TitleGenState {
    closed: bool,
    in_flight: bool,
    epoch: u64,
    cancel_tx: Option<oneshot::Sender<()>>,
    ephemeral_thread: Option<(String, mpsc::UnboundedSender<(String, Value)>)>,
}

/// Runs ephemeral read-only Codex title generation turns off the primary conversation thread
/// and writes the resulting title back via `thread/name/set`.
pub(super) struct CodexTitleGenerator {
    server: Arc<CodexSharedServer>,
    subscriber_id: u64,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    state: Mutex<TitleGenState>,
}

impl CodexTitleGenerator {
    pub(super) fn new(
        server: Arc<CodexSharedServer>,
        subscriber_id: u64,
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    ) -> Arc<Self> {
        Arc::new(Self {
            server,
            subscriber_id,
            events_tx,
            state: Mutex::new(TitleGenState {
                closed: false,
                in_flight: false,
                epoch: 0,
                cancel_tx: None,
                ephemeral_thread: None,
            }),
        })
    }

    /// Cancels any in-flight title generation so a user-authored rename always wins.
    pub(super) fn cancel(&self) {
        let mut guard = self.state.lock();

        guard.epoch = guard.epoch.wrapping_add(1);

        if let Some(cancel_tx) = guard.cancel_tx.take() {
            let _ = cancel_tx.send(());
        }
    }

    /// Permanently stops title generation when the parent Codex client closes or disconnects.
    pub(super) fn close(&self) {
        let mut guard = self.state.lock();

        guard.closed = true;
        guard.in_flight = false;
        guard.epoch = guard.epoch.wrapping_add(1);

        if let Some(cancel_tx) = guard.cancel_tx.take() {
            let _ = cancel_tx.send(());
        }

        guard.ephemeral_thread = None;
    }

    /// Routes an app-server notification into the active ephemeral title thread if it belongs there.
    pub(super) fn route_notification(
        &self,
        incoming_thread_id: Option<&str>,
        method: &str,
        params: &Value,
    ) -> bool {
        let tx = {
            let guard = self.state.lock();

            incoming_thread_id.and_then(|tid| {
                guard
                    .ephemeral_thread
                    .as_ref()
                    .filter(|(ephemeral_tid, _)| ephemeral_tid == tid)
                    .map(|(_, sender)| sender.clone())
            })
        };

        if let Some(sender) = tx {
            let _ = sender.send((method.to_string(), params.clone()));

            return true;
        }

        false
    }

    /// Returns whether `incoming_thread_id` matches the active ephemeral title generation thread.
    pub(super) fn is_ephemeral_thread(&self, incoming_thread_id: Option<&str>) -> bool {
        incoming_thread_id.is_some_and(|tid| {
            self.state
                .lock()
                .ephemeral_thread
                .as_ref()
                .is_some_and(|(ephemeral_tid, _)| ephemeral_tid == tid)
        })
    }

    pub(super) fn spawn(
        self: &Arc<Self>,
        root_thread_id: String,
        cwd: String,
        model: Option<String>,
        prompt: String,
    ) {
        let Some(provisional_title) = provisional_title_from_prompt(&prompt) else {
            return;
        };

        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

        let epoch = {
            let mut guard = self.state.lock();

            if guard.closed || guard.in_flight {
                return;
            }

            guard.in_flight = true;
            guard.cancel_tx = Some(cancel_tx);

            guard.epoch
        };

        let generator = Arc::clone(self);

        tokio::spawn(async move {
            generator
                .run(
                    epoch,
                    root_thread_id,
                    cwd,
                    model,
                    prompt,
                    provisional_title,
                    cancel_rx,
                )
                .await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        self: Arc<Self>,
        epoch: u64,
        root_thread_id: String,
        cwd: String,
        model: Option<String>,
        prompt: String,
        provisional_title: String,
        mut cancel_rx: oneshot::Receiver<()>,
    ) {
        let deadline = Instant::now() + CODEX_TITLE_GENERATION_TIMEOUT;
        let start_params = build_codex_title_thread_start_params(&cwd, model.as_deref());

        let mut cancelled = false;
        let mut generated_title: Option<String> = None;
        let mut title_thread_id: Option<String> = None;
        let mut title_turn_id: Option<String> = None;
        let mut completed = false;
        let mut failure_reason: Option<String> = None;

        let start_outcome = tokio::select! {
            _ = &mut cancel_rx => {
                cancelled = true;

                None
            }

            res = timeout_at(deadline, self.server.request("thread/start", start_params)) => {
                match res {
                    Ok(Ok(val)) => Some(val),
                    Ok(Err(err)) => {
                        failure_reason = Some(format!("thread/start failed: {err}"));

                        None
                    }
                    Err(_) => {
                        failure_reason = Some("thread/start timed out".to_string());

                        None
                    }
                }
            }
        };

        if !cancelled && let Some(start_resp) = start_outcome {
            if let Some(ephemeral_tid) = extract_thread_id(&start_resp) {
                let (notif_tx, mut notif_rx) = mpsc::unbounded_channel::<(String, Value)>();

                title_thread_id = Some(ephemeral_tid.clone());

                {
                    let mut guard = self.state.lock();

                    if guard.closed || guard.epoch != epoch {
                        cancelled = true;
                    } else {
                        guard.ephemeral_thread = Some((ephemeral_tid.clone(), notif_tx));
                    }
                }

                if !cancelled {
                    self.server
                        .register_thread(ephemeral_tid.clone(), self.subscriber_id);

                    let turn_params = build_codex_title_turn_start_params(&ephemeral_tid, &prompt);

                    let turn_outcome = tokio::select! {
                        _ = &mut cancel_rx => {
                            cancelled = true;

                            None
                        }

                        res = timeout_at(deadline, self.server.request("turn/start", turn_params)) => {
                            match res {
                                Ok(Ok(val)) => Some(val),
                                Ok(Err(err)) => {
                                    failure_reason = Some(format!("turn/start failed: {err}"));

                                    None
                                }
                                Err(_) => {
                                    failure_reason = Some("turn/start timed out".to_string());

                                    None
                                }
                            }
                        }
                    };

                    if !cancelled && let Some(turn_resp) = turn_outcome {
                        title_turn_id = turn_resp
                            .get("turn")
                            .and_then(|val| val.get("id"))
                            .and_then(Value::as_str)
                            .or_else(|| turn_resp.get("turnId").and_then(Value::as_str))
                            .map(str::to_string);

                        let mut output = String::new();

                        loop {
                            let next_msg = tokio::select! {
                                _ = &mut cancel_rx => {
                                    cancelled = true;

                                    None
                                }

                                res = timeout_at(deadline, notif_rx.recv()) => {
                                    match res {
                                        Ok(Some(msg)) => Some(msg),
                                        Ok(None) => {
                                            failure_reason = Some("notification channel closed before turn/completed".to_string());

                                            None
                                        }
                                        Err(_) => {
                                            failure_reason = Some("timed out waiting for turn/completed".to_string());

                                            None
                                        }
                                    }
                                }
                            };

                            let Some((method, params)) = next_msg else {
                                break;
                            };

                            match method.as_str() {
                                "turn/started" => {
                                    if title_turn_id.is_none() {
                                        title_turn_id = params
                                            .get("turn")
                                            .and_then(|val| val.get("id"))
                                            .and_then(Value::as_str)
                                            .map(str::to_string);
                                    }
                                }
                                "item/agentMessage/delta" => {
                                    if let Some(delta) = params.get("delta").and_then(Value::as_str)
                                    {
                                        output.push_str(delta);
                                    }
                                }
                                "item/completed" => {
                                    if output.is_empty()
                                        && let Some(item) =
                                            params.get("item").and_then(Value::as_object)
                                        && item.get("type").and_then(Value::as_str)
                                            == Some("agentMessage")
                                        && let Some(text) = item.get("text").and_then(Value::as_str)
                                    {
                                        output.push_str(text);
                                    }
                                }
                                "turn/completed" => {
                                    let status = params
                                        .get("turn")
                                        .and_then(|val| val.get("status"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("completed");

                                    completed = true;

                                    if status == "completed" {
                                        generated_title = parse_codex_generated_title(&output);

                                        if generated_title.is_none() {
                                            let preview: String =
                                                output.trim().chars().take(160).collect();

                                            failure_reason = Some(format!(
                                                "invalid generated title output: {preview:?}"
                                            ));
                                        }
                                    } else {
                                        let turn_err = params
                                            .get("turn")
                                            .and_then(|val| val.get("error"))
                                            .map(|err| err.to_string())
                                            .unwrap_or_default();

                                        failure_reason = Some(format!(
                                            "turn/completed with status={status} error={turn_err}"
                                        ));
                                    }

                                    break;
                                }
                                "error" => {
                                    let will_retry = params
                                        .get("willRetry")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);

                                    if !will_retry {
                                        completed = true;

                                        failure_reason =
                                            Some(format!("ephemeral turn error: {params}"));

                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
            } else {
                failure_reason = Some(format!("thread/start missing thread id: {start_resp}"));
            }
        }

        if let Some(ephemeral_tid) = title_thread_id {
            {
                let mut guard = self.state.lock();

                if guard
                    .ephemeral_thread
                    .as_ref()
                    .is_some_and(|(tid, _)| tid == &ephemeral_tid)
                {
                    guard.ephemeral_thread = None;
                }
            }

            self.server
                .unregister_thread(&ephemeral_tid, self.subscriber_id);

            if !completed && let Some(turn_id) = title_turn_id {
                let _ = self
                    .server
                    .request(
                        "turn/interrupt",
                        json!({ "threadId": ephemeral_tid, "turnId": turn_id }),
                    )
                    .await;
            }

            let _ = self
                .server
                .request("thread/unsubscribe", json!({ "threadId": ephemeral_tid }))
                .await;
        }

        let should_apply = {
            let mut guard = self.state.lock();

            if guard.epoch == epoch {
                guard.in_flight = false;
                guard.cancel_tx = None;
            }

            !cancelled && !guard.closed && guard.epoch == epoch
        };

        if !should_apply {
            return;
        }

        if generated_title.is_none() {
            tracing::debug!(
                thread_id = %root_thread_id,
                model = ?model,
                reason = failure_reason.as_deref().unwrap_or("unknown"),
                fallback_title = %provisional_title,
                "Codex automatic title generation failed; falling back to provisional title"
            );
        }

        let resolved_title = generated_title.unwrap_or(provisional_title);

        if let Err(error) = self
            .server
            .request(
                "thread/name/set",
                json!({
                    "threadId": root_thread_id,
                    "name": resolved_title,
                }),
            )
            .await
        {
            tracing::debug!(
                error = %error,
                thread_id = %root_thread_id,
                "Codex thread/name/set failed after title generation"
            );
        }

        let _ = self.events_tx.send(ClientEvent::SessionInfoUpdated {
            title: Some(resolved_title),
            updated_at_ms: None,
        });
    }
}

fn extract_thread_id(response: &Value) -> Option<String> {
    response
        .get("thread")
        .and_then(|thread| thread.get("id"))
        .and_then(Value::as_str)
        .or_else(|| response.get("threadId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

/// Builds `thread/start` parameters for an ephemeral, read-only Codex title generation thread
/// with tools, hooks, and subagent features disabled.
pub fn build_codex_title_thread_start_params(cwd: &str, model: Option<&str>) -> Value {
    let mut config = Map::new();

    for key in [
        "features.enable_fanout",
        "features.hooks",
        "features.multi_agent",
        "features.multi_agent_v2",
        "features.plugins",
        "features.shell_snapshot",
        "features.tool_suggest",
    ] {
        config.insert(key.to_string(), Value::Bool(false));
    }

    config.insert(
        "web_search".to_string(),
        Value::String("disabled".to_string()),
    );

    let mut params = Map::new();

    if !cwd.trim().is_empty() {
        params.insert("cwd".to_string(), Value::String(cwd.trim().to_string()));
    }

    params.insert("ephemeral".to_string(), Value::Bool(true));

    params.insert(
        "approvalPolicy".to_string(),
        Value::String("never".to_string()),
    );

    params.insert("allowProviderModelFallback".to_string(), Value::Bool(true));

    if let Some(slug) = model.map(str::trim).filter(|val| !val.is_empty()) {
        params.insert("model".to_string(), Value::String(slug.to_string()));
    }

    params.insert("config".to_string(), Value::Object(config));

    Value::Object(params)
}

/// Builds `turn/start` parameters for Codex structured JSON title generation using the
/// `thread_title` turn trigger.
pub fn build_codex_title_turn_start_params(thread_id: &str, prompt: &str) -> Value {
    let bounded_prompt: String = prompt
        .trim()
        .chars()
        .take(CODEX_TITLE_PROMPT_CHARS)
        .collect();

    let instruction = [
        "Generate a concise UI title for the coding task in the user prompt.",
        "Use at most 36 characters and fewer than five words when practical.",
        "Use the user's language and preserve any issue identifier.",
        "Prefer an action verb for a requested change and a discovery verb for a question.",
        "Do not answer the prompt or perform the task.",
        "Return plain text in the structured title field without quotes, markup, or trailing punctuation.",
        "",
        "User prompt:",
        &bounded_prompt,
    ]
    .join("\n");

    json!({
        "threadId": thread_id,
        "turnTrigger": "thread_title",
        "input": [{ "type": "text", "text": instruction }],
        "approvalPolicy": "never",
        "sandboxPolicy": { "type": "readOnly" },
        "effort": "low",
        "serviceTier": Value::Null,
        "outputSchema": {
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": CODEX_GENERATED_TITLE_CHARS,
                },
            },
            "required": ["title"],
            "additionalProperties": false,
        },
    })
}

/// Extracts and validates the structured JSON `{"title": "..."}` response produced by Codex's
/// ephemeral title turn.
pub fn parse_codex_generated_title(message: &str) -> Option<String> {
    let trimmed = message.trim();

    let json_body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);

    let value: Value = serde_json::from_str(json_body).ok()?;

    let normalized = value
        .get("title")
        .and_then(Value::as_str)?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    if normalized.is_empty() || normalized.chars().count() > CODEX_GENERATED_TITLE_CHARS {
        return None;
    }

    Some(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_and_fenced_titles_with_length_guard() {
        assert_eq!(
            parse_codex_generated_title(r#"{"title": "  Fix   tab title  "}"#),
            Some("Fix tab title".to_string())
        );

        assert_eq!(
            parse_codex_generated_title("```json\n{\"title\": \"Audit WAL schema\"}\n```"),
            Some("Audit WAL schema".to_string())
        );

        assert_eq!(parse_codex_generated_title(r#"{"title": "   "}"#), None);

        let too_long = "a".repeat(CODEX_GENERATED_TITLE_CHARS + 1);

        assert_eq!(
            parse_codex_generated_title(&format!(r#"{{"title": "{too_long}"}}"#)),
            None
        );
    }

    #[test]
    fn builds_ephemeral_read_only_title_params() {
        let thread = build_codex_title_thread_start_params("/repo", Some("gpt-5.4"));

        assert_eq!(thread["ephemeral"], Value::Bool(true));
        assert_eq!(thread["approvalPolicy"], Value::String("never".to_string()));
        assert_eq!(thread["model"], Value::String("gpt-5.4".to_string()));
        assert_eq!(
            thread["config"]["web_search"],
            Value::String("disabled".to_string())
        );

        let turn = build_codex_title_turn_start_params("thread-ephemeral", "Fix tab title");

        assert_eq!(
            turn["turnTrigger"],
            Value::String("thread_title".to_string())
        );
        assert_eq!(
            turn["sandboxPolicy"]["type"],
            Value::String("readOnly".to_string())
        );
        assert_eq!(turn["effort"], Value::String("low".to_string()));
    }
}
