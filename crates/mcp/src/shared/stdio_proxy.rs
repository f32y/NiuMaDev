use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::error::ChatError;
use nmd_agent_core::json_rpc::{JsonRpcClient, JsonRpcEvent, JsonRpcRawReply};
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess};
use nmd_agent_core::stdio_transport::{StdioLineTransport, StdioTransportConfig};
use nmd_storage::mcp::McpKeyValueEntry;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::debug;
use url::Url;

use crate::http_rpc::{json_rpc_error, json_rpc_result, parse_json_rpc_message};
use crate::shared::launcher::spawn_mcp_process;

const UPSTREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const UPSTREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

/// Shared upstream Stdio MCP subprocess multiplexed across concurrent Streamable HTTP clients.
///
/// Performs the MCP `initialize` / `notifications/initialized` handshake once on startup and
/// serves cached initialization metadata to every connecting HTTP session while transparently
/// forwarding tool/resource/prompt requests with lossless JSON-RPC error preservation.
pub(crate) struct StdioMcpUpstream {
    process: Arc<ManagedProcess>,
    rpc: Arc<JsonRpcClient>,
    initialize_result: Value,
    inflight_by_client_id: Arc<Mutex<HashMap<String, i64>>>,
    events_task: Mutex<Option<JoinHandle<()>>>,
}

impl StdioMcpUpstream {
    pub(crate) async fn start(
        command: &str,
        args: &[String],
        env_entries: &[McpKeyValueEntry],
        cwd: Option<PathBuf>,
        on_closed: impl FnOnce(String) + Send + 'static,
    ) -> Result<Arc<Self>, ChatError> {
        let (process, stdin, stdout) = spawn_mcp_process(
            command,
            args.to_vec(),
            env_entries,
            cwd.clone(),
            "Stdio MCP server requires a non-empty command",
        )
        .await?;

        let (transport, incoming_rx) =
            StdioLineTransport::start(stdout, stdin, StdioTransportConfig::default());
        let (rpc, events_rx) = JsonRpcClient::start(transport, incoming_rx);
        let inflight_by_client_id = Arc::new(Mutex::new(HashMap::new()));
        let roots_payload = build_roots_list_result(cwd.as_deref());

        let events_task = spawn_events_task(
            Arc::clone(&process),
            Arc::clone(&inflight_by_client_id),
            events_rx,
            roots_payload,
            on_closed,
        );

        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {
                "roots": { "listChanged": false }
            },
            "clientInfo": {
                "name": "NiuMaDev",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });

        let init_reply =
            match rpc.enqueue_raw_request("initialize", init_params, UPSTREAM_HANDSHAKE_TIMEOUT) {
                Ok(call) => call.response.await,
                Err(err) => JsonRpcRawReply::TransportClosed(err.to_string()),
            };

        let init_result = match init_reply {
            JsonRpcRawReply::Result(res) => res,
            JsonRpcRawReply::Error(err) => {
                let stderr = format_stderr_tail(&process.recent_stderr());
                events_task.abort();
                rpc.close().await;
                process.terminate(DEFAULT_TERMINATE_GRACE).await;

                return Err(ChatError::internal(append_stderr(
                    format!("Upstream Stdio MCP initialize failed: {err}"),
                    stderr,
                )));
            }
            JsonRpcRawReply::WriteFailed(err) => {
                let stderr = format_stderr_tail(&process.recent_stderr());
                events_task.abort();
                rpc.close().await;
                process.terminate(DEFAULT_TERMINATE_GRACE).await;

                return Err(ChatError::not_ready(append_stderr(
                    format!("Upstream Stdio MCP exited during initialize: {err}"),
                    stderr,
                )));
            }
            JsonRpcRawReply::TransportClosed(reason) => {
                let stderr = format_stderr_tail(&process.recent_stderr());
                events_task.abort();
                rpc.close().await;
                process.terminate(DEFAULT_TERMINATE_GRACE).await;

                return Err(ChatError::not_ready(append_stderr(
                    format!("Upstream Stdio MCP exited during initialize: {reason}"),
                    stderr,
                )));
            }
            JsonRpcRawReply::TimedOut => {
                let stderr = format_stderr_tail(&process.recent_stderr());
                events_task.abort();
                rpc.close().await;
                process.terminate(DEFAULT_TERMINATE_GRACE).await;

                return Err(ChatError::internal(append_stderr(
                    "Timed out waiting for upstream Stdio MCP initialize".to_string(),
                    stderr,
                )));
            }
        };

        if let Err(err) = rpc.notify("notifications/initialized", Value::Null).await {
            let stderr = format_stderr_tail(&process.recent_stderr());
            events_task.abort();
            rpc.close().await;
            process.terminate(DEFAULT_TERMINATE_GRACE).await;

            return Err(ChatError::internal(append_stderr(
                format!("Failed sending notifications/initialized: {err}"),
                stderr,
            )));
        }

        Ok(Arc::new(Self {
            process,
            rpc,
            initialize_result: init_result,
            inflight_by_client_id,
            events_task: Mutex::new(Some(events_task)),
        }))
    }

    pub(crate) fn is_alive(&self) -> bool {
        !self.rpc.is_closed() && self.process.try_exit_status().is_none()
    }

    /// Handles a single JSON-RPC 2.0 message from a Streamable HTTP client.
    ///
    /// Returns `Some(reply)` for requests expecting a response, or `None` for notifications.
    pub(crate) async fn handle_json_rpc(&self, raw: &Value) -> Option<Value> {
        let message = match parse_json_rpc_message(raw) {
            Ok(message) => message,
            Err(reply) => return reply,
        };

        let method_name = message.method;
        let params = message.params.cloned();

        // Notifications (no id).
        let Some(req_id) = message.id else {
            match method_name {
                "notifications/initialized" => return None,
                "notifications/cancelled" => {
                    self.forward_cancellation(params.as_ref()).await;
                    return None;
                }
                _ => {
                    if let Ok(encoded) = serde_json::to_string(raw) {
                        let _ = self.rpc.transport().write_line(&encoded).await;
                    }
                    return None;
                }
            }
        };

        // Intercept per-client lifecycle/health methods locally so upstream sees one clean session.
        match method_name {
            "initialize" => {
                if !self.is_alive() {
                    let reason = self.closed_reason();
                    return Some(json_rpc_error(req_id, -32000, &reason));
                }
                return Some(json_rpc_result(req_id, self.initialize_result.clone()));
            }
            "ping" => {
                if !self.is_alive() {
                    let reason = self.closed_reason();
                    return Some(json_rpc_error(req_id, -32000, &reason));
                }
                return Some(json_rpc_result(req_id, json!({})));
            }
            _ => {}
        }

        let client_id_key = canonical_id_key(&req_id);

        let call = match self.rpc.enqueue_raw_request(
            method_name,
            params.unwrap_or(Value::Null),
            UPSTREAM_REQUEST_TIMEOUT,
        ) {
            Ok(call) => call,
            Err(_) => {
                let reason = self.closed_reason();
                return Some(json_rpc_error(req_id, -32000, &reason));
            }
        };

        let upstream_id = call.id;
        self.inflight_by_client_id
            .lock()
            .insert(client_id_key.clone(), upstream_id);

        let mut guard = InflightRequestGuard {
            rpc: Arc::clone(&self.rpc),
            inflight_by_client_id: Arc::clone(&self.inflight_by_client_id),
            upstream_id,
            client_id_key,
            completed: false,
        };

        match call.response.await {
            JsonRpcRawReply::Result(result) => {
                guard.completed = true;
                guard.cleanup_client_id();
                Some(json_rpc_result(req_id, result))
            }
            JsonRpcRawReply::Error(error_obj) => {
                guard.completed = true;
                guard.cleanup_client_id();

                Some(json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": error_obj,
                }))
            }
            JsonRpcRawReply::WriteFailed(_) | JsonRpcRawReply::TransportClosed(_) => {
                guard.completed = true;
                guard.cleanup_client_id();
                let reason = self.closed_reason();
                Some(json_rpc_error(req_id, -32000, &reason))
            }
            JsonRpcRawReply::TimedOut => {
                // Keep `guard.completed == false` so dropping the guard also cancels upstream.
                Some(json_rpc_error(
                    req_id,
                    -32001,
                    &format!("Timed out waiting for MCP server response to '{method_name}'"),
                ))
            }
        }
    }

    async fn forward_cancellation(&self, params: Option<&Value>) {
        let Some(params_obj) = params.and_then(Value::as_object) else {
            return;
        };
        let Some(client_req_id) = params_obj.get("requestId") else {
            return;
        };

        let key = canonical_id_key(client_req_id);
        let upstream_id = self.inflight_by_client_id.lock().get(&key).copied();

        let Some(upstream_id) = upstream_id else {
            return;
        };

        let mut forwarded_params = params_obj.clone();
        forwarded_params.insert("requestId".to_string(), Value::Number(upstream_id.into()));

        let _ = self
            .rpc
            .notify("notifications/cancelled", Value::Object(forwarded_params))
            .await;
    }

    fn closed_reason(&self) -> String {
        let base = self
            .rpc
            .closed_reason()
            .unwrap_or_else(|| "Shared Stdio MCP server is not running".to_string());
        append_stderr(base, format_stderr_tail(&self.process.recent_stderr()))
    }

    pub(crate) async fn shutdown(&self) {
        self.inflight_by_client_id.lock().clear();

        if let Some(handle) = self.events_task.lock().take() {
            handle.abort();
        }

        self.rpc.close().await;
        self.process.terminate(DEFAULT_TERMINATE_GRACE).await;
    }
}

impl Drop for StdioMcpUpstream {
    fn drop(&mut self) {
        self.inflight_by_client_id.lock().clear();

        if let Some(handle) = self.events_task.get_mut().take() {
            handle.abort();
        }
    }
}

struct InflightRequestGuard {
    rpc: Arc<JsonRpcClient>,
    inflight_by_client_id: Arc<Mutex<HashMap<String, i64>>>,
    upstream_id: i64,
    client_id_key: String,
    completed: bool,
}

impl InflightRequestGuard {
    fn cleanup_client_id(&self) {
        let mut map = self.inflight_by_client_id.lock();

        if map.get(&self.client_id_key) == Some(&self.upstream_id) {
            map.remove(&self.client_id_key);
        }
    }
}

impl Drop for InflightRequestGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }

        self.rpc.cancel_pending(self.upstream_id);
        self.cleanup_client_id();

        let note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {
                "requestId": self.upstream_id,
                "reason": "HTTP client disconnected or timed out",
            }
        });

        if let Ok(encoded) = serde_json::to_string(&note) {
            let _ = self.rpc.transport().enqueue_line(&encoded);
        }
    }
}

fn spawn_events_task(
    process: Arc<ManagedProcess>,
    inflight_by_client_id: Arc<Mutex<HashMap<String, i64>>>,
    mut events_rx: mpsc::UnboundedReceiver<JsonRpcEvent>,
    roots_payload: Value,
    on_closed: impl FnOnce(String) + Send + 'static,
) -> JoinHandle<()> {
    let mut on_closed = Some(on_closed);

    tokio::spawn(async move {
        while let Some(event) = events_rx.recv().await {
            match event {
                JsonRpcEvent::Notification { method, .. } => {
                    debug!(
                        method = method.as_str(),
                        "received notification from shared Stdio MCP server"
                    );
                }
                JsonRpcEvent::ServerRequest {
                    method, responder, ..
                } => match method.as_str() {
                    "ping" => {
                        let _ = responder.respond_ok(json!({}));
                    }
                    "roots/list" => {
                        let _ = responder.respond_ok(roots_payload.clone());
                    }
                    other => {
                        let _ = responder.respond_error(
                            -32601,
                            &format!("Method '{other}' is not supported by shared MCP proxy"),
                        );
                    }
                },
                JsonRpcEvent::Closed { reason } => {
                    inflight_by_client_id.lock().clear();
                    let full_reason =
                        append_stderr(reason, format_stderr_tail(&process.recent_stderr()));

                    if let Some(cb) = on_closed.take() {
                        cb(full_reason);
                    }

                    break;
                }
            }
        }
    })
}

fn canonical_id_key(id: &Value) -> String {
    match id {
        Value::Number(n) => format!("n:{n}"),
        Value::String(s) => format!("s:{s}"),
        other => format!("o:{other}"),
    }
}

fn build_roots_list_result(cwd: Option<&Path>) -> Value {
    let roots = cwd
        .and_then(|dir| Url::from_file_path(dir).ok())
        .map(|uri| {
            let name = cwd
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())
                .unwrap_or("workspace");

            vec![json!({
                "uri": uri.to_string(),
                "name": name,
            })]
        })
        .unwrap_or_default();

    json!({ "roots": roots })
}

pub(crate) fn format_stderr_tail(lines: &[String]) -> Option<String> {
    let non_empty: Vec<&str> = lines
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    if non_empty.is_empty() {
        return None;
    }

    let start = non_empty.len().saturating_sub(4);
    Some(non_empty[start..].join(" | "))
}

pub(crate) fn append_stderr(message: String, stderr: Option<String>) -> String {
    match stderr {
        Some(tail) if !tail.is_empty() => format!("{message} ({tail})"),
        _ => message,
    }
}
