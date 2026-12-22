use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use nmd_platform::login_env::{LoginShellEnv, set_env_key};
use nmd_storage::mcp::McpKeyValueEntry;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::debug;
use url::Url;

use crate::builtin_mcp::{json_rpc_error, json_rpc_result};
use crate::error::ChatError;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use crate::stdio_transport::{StdioIncoming, StdioLineTransport, StdioTransportConfig};

const UPSTREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const UPSTREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

enum RawJsonRpcReply {
    Result(Value),
    Error(Value),
    TransportClosed(String),
}

struct UpstreamState {
    pending: HashMap<i64, oneshot::Sender<RawJsonRpcReply>>,
    inflight_by_client_id: HashMap<String, i64>,
    closed: bool,
    close_reason: Option<String>,
}

/// Shared upstream Stdio MCP subprocess multiplexed across concurrent Streamable HTTP clients.
///
/// Performs the MCP `initialize` / `notifications/initialized` handshake once on startup and
/// serves cached initialization metadata to every connecting HTTP session while transparently
/// forwarding tool/resource/prompt requests with lossless JSON-RPC error preservation.
pub(crate) struct StdioMcpUpstream {
    process: Arc<ManagedProcess>,
    transport: Arc<StdioLineTransport>,
    next_id: AtomicI64,
    initialize_result: Value,
    state: Arc<Mutex<UpstreamState>>,
    pump_task: Mutex<Option<JoinHandle<()>>>,
}

impl StdioMcpUpstream {
    pub(crate) async fn start(
        command: &str,
        args: &[String],
        env_entries: &[McpKeyValueEntry],
        cwd: Option<PathBuf>,
        on_closed: impl FnOnce(String) + Send + 'static,
    ) -> Result<Arc<Self>, ChatError> {
        let trimmed_cmd = command.trim();

        if trimmed_cmd.is_empty() {
            return Err(ChatError::invalid_request(
                "Stdio MCP server requires a non-empty command",
            ));
        }

        let mut env = LoginShellEnv::resolve_async().await;

        for entry in env_entries {
            let name = entry.name.trim();

            if !name.is_empty() {
                set_env_key(&mut env, name.to_string(), entry.value.clone());
            }
        }

        let resolved = LoginShellEnv::resolve_executable(trimmed_cmd, &env)
            .unwrap_or_else(|| PathBuf::from(trimmed_cmd));

        let (program, final_args) =
            LoginShellEnv::prepare_command_with_windows_shim(resolved, args.to_vec(), &env);

        let (process, stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
            program,
            args: final_args,
            cwd: cwd.clone(),
            env,
            unset_env: Vec::new(),
            debug_log_path: None,
        })?;

        let process = Arc::new(process);

        let (transport, incoming_rx) =
            StdioLineTransport::start(stdout, stdin, StdioTransportConfig::default());

        let state = Arc::new(Mutex::new(UpstreamState {
            pending: HashMap::new(),
            inflight_by_client_id: HashMap::new(),
            closed: false,
            close_reason: None,
        }));

        let roots_payload = build_roots_list_result(cwd.as_deref());

        let pump_task = spawn_upstream_pump(
            Arc::clone(&process),
            Arc::clone(&state),
            Arc::clone(&transport),
            incoming_rx,
            roots_payload,
            on_closed,
        );

        let upstream = Arc::new(Self {
            process,
            transport,
            next_id: AtomicI64::new(1),
            initialize_result: Value::Null,
            state,
            pump_task: Mutex::new(Some(pump_task)),
        });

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

        let init_reply = upstream
            .send_raw_request(
                "initialize",
                Some(init_params),
                None,
                UPSTREAM_HANDSHAKE_TIMEOUT,
            )
            .await;

        let init_result = match init_reply {
            RawJsonRpcReply::Result(res) => res,
            RawJsonRpcReply::Error(err) => {
                let stderr = format_stderr_tail(&upstream.process.recent_stderr());

                upstream.shutdown().await;

                return Err(ChatError::internal(append_stderr(
                    format!("Upstream Stdio MCP initialize failed: {err}"),
                    stderr,
                )));
            }
            RawJsonRpcReply::TransportClosed(reason) => {
                let stderr = format_stderr_tail(&upstream.process.recent_stderr());

                upstream.shutdown().await;

                return Err(ChatError::not_ready(append_stderr(
                    format!("Upstream Stdio MCP exited during initialize: {reason}"),
                    stderr,
                )));
            }
        };

        let initialized_note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        });

        if let Err(err) = upstream.write_json(&initialized_note).await {
            let stderr = format_stderr_tail(&upstream.process.recent_stderr());

            upstream.shutdown().await;

            return Err(ChatError::internal(append_stderr(
                format!("Failed sending notifications/initialized: {err}"),
                stderr,
            )));
        }

        // Reconstruct with immutable cached `initialize_result` by unwrapping the unique Arc.
        let mut inner = Arc::try_unwrap(upstream)
            .map_err(|_| ChatError::internal("Unexpected shared reference during MCP init"))?;

        inner.initialize_result = init_result;

        Ok(Arc::new(inner))
    }

    pub(crate) fn is_alive(&self) -> bool {
        !self.state.lock().closed && self.process.try_exit_status().is_none()
    }

    /// Handles a single JSON-RPC 2.0 message from a Streamable HTTP client.
    ///
    /// Returns `Some(reply)` for requests expecting a response, or `None` for notifications.
    pub(crate) async fn handle_json_rpc(&self, raw: &Value) -> Option<Value> {
        let Some(obj) = raw.as_object() else {
            return Some(json_rpc_error(Value::Null, -32600, "Invalid Request"));
        };

        let id = match obj.get("id") {
            Some(Value::String(s)) => Some(Value::String(s.clone())),
            Some(Value::Number(n)) => Some(Value::Number(n.clone())),
            _ => None,
        };

        let jsonrpc = obj.get("jsonrpc").and_then(Value::as_str);
        let method = obj.get("method").and_then(Value::as_str);

        if jsonrpc != Some("2.0") || method.is_none() {
            return id.map(|req_id| json_rpc_error(req_id, -32600, "Invalid JSON-RPC 2.0 request"));
        }

        let method_name = method.unwrap_or_default();
        let params = obj.get("params").cloned();

        // Notifications (no id).
        let Some(req_id) = id else {
            match method_name {
                "notifications/initialized" => return None,
                "notifications/cancelled" => {
                    self.forward_cancellation(params.as_ref()).await;

                    return None;
                }
                _ => {
                    let _ = self.write_json(raw).await;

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

        match self
            .send_raw_request(
                method_name,
                params,
                Some(client_id_key),
                UPSTREAM_REQUEST_TIMEOUT,
            )
            .await
        {
            RawJsonRpcReply::Result(result) => Some(json_rpc_result(req_id, result)),
            RawJsonRpcReply::Error(error_obj) => Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": error_obj,
            })),
            RawJsonRpcReply::TransportClosed(reason) => {
                Some(json_rpc_error(req_id, -32000, &reason))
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

        let upstream_id = self.state.lock().inflight_by_client_id.get(&key).copied();

        let Some(upstream_id) = upstream_id else {
            return;
        };

        let mut forwarded_params = params_obj.clone();

        forwarded_params.insert("requestId".to_string(), Value::Number(upstream_id.into()));

        let note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": Value::Object(forwarded_params),
        });

        let _ = self.write_json(&note).await;
    }

    async fn send_raw_request(
        &self,
        method: &str,
        params: Option<Value>,
        client_id_key: Option<String>,
        request_timeout: Duration,
    ) -> RawJsonRpcReply {
        let upstream_id = self.next_id.fetch_add(1, Ordering::Relaxed);

        let mut payload = Map::new();

        payload.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        payload.insert("id".to_string(), Value::Number(upstream_id.into()));
        payload.insert("method".to_string(), Value::String(method.to_string()));

        if let Some(params_val) = params
            && !params_val.is_null()
        {
            payload.insert("params".to_string(), params_val);
        }

        let encoded = match serde_json::to_string(&Value::Object(payload)) {
            Ok(text) => text,
            Err(err) => {
                return RawJsonRpcReply::Error(json!({
                    "code": -32603,
                    "message": format!("Failed serializing JSON-RPC request: {err}"),
                }));
            }
        };

        let (resp_tx, resp_rx) = oneshot::channel();

        {
            let mut guard = self.state.lock();

            if guard.closed {
                let reason = guard
                    .close_reason
                    .clone()
                    .unwrap_or_else(|| "Shared Stdio MCP server is closed".to_string());

                return RawJsonRpcReply::TransportClosed(reason);
            }

            guard.pending.insert(upstream_id, resp_tx);

            if let Some(ref key) = client_id_key {
                guard.inflight_by_client_id.insert(key.clone(), upstream_id);
            }
        }

        let mut guard = InflightRequestGuard {
            state: Arc::clone(&self.state),
            transport: Arc::clone(&self.transport),
            upstream_id,
            client_id_key,
            completed: false,
        };

        if let Err(err) = self.transport.write_line(&encoded).await {
            guard.completed = true;

            guard.cleanup_maps();

            return RawJsonRpcReply::TransportClosed(err.to_string());
        }

        match timeout(request_timeout, resp_rx).await {
            Ok(Ok(reply)) => {
                guard.completed = true;

                guard.cleanup_maps();

                reply
            }
            Ok(Err(_)) => {
                guard.completed = true;

                guard.cleanup_maps();

                RawJsonRpcReply::TransportClosed(self.closed_reason())
            }
            Err(_) => {
                // Keep `guard.completed == false` so dropping the guard also cancels upstream.
                RawJsonRpcReply::Error(json!({
                    "code": -32001,
                    "message": format!("Timed out waiting for MCP server response to '{method}'"),
                }))
            }
        }
    }

    async fn write_json(&self, value: &Value) -> Result<(), ChatError> {
        let encoded = serde_json::to_string(value)?;

        self.transport.write_line(&encoded).await
    }

    fn closed_reason(&self) -> String {
        self.state
            .lock()
            .close_reason
            .clone()
            .unwrap_or_else(|| "Shared Stdio MCP server is not running".to_string())
    }

    pub(crate) async fn shutdown(&self) {
        fail_all_pending(&self.state, "Shared Stdio MCP server shut down");

        if let Some(handle) = self.pump_task.lock().take() {
            handle.abort();
        }

        self.transport.close().await;
        self.process.terminate(DEFAULT_TERMINATE_GRACE).await;
    }
}

impl Drop for StdioMcpUpstream {
    fn drop(&mut self) {
        fail_all_pending(&self.state, "Shared Stdio MCP server dropped");

        if let Some(handle) = self.pump_task.get_mut().take() {
            handle.abort();
        }
    }
}

struct InflightRequestGuard {
    state: Arc<Mutex<UpstreamState>>,
    transport: Arc<StdioLineTransport>,
    upstream_id: i64,
    client_id_key: Option<String>,
    completed: bool,
}

impl InflightRequestGuard {
    fn cleanup_maps(&self) {
        let mut guard = self.state.lock();

        guard.pending.remove(&self.upstream_id);

        if let Some(ref key) = self.client_id_key
            && guard.inflight_by_client_id.get(key) == Some(&self.upstream_id)
        {
            guard.inflight_by_client_id.remove(key);
        }
    }
}

impl Drop for InflightRequestGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }

        self.cleanup_maps();

        let note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": {
                "requestId": self.upstream_id,
                "reason": "HTTP client disconnected or timed out",
            }
        });

        if let Ok(encoded) = serde_json::to_string(&note) {
            let _ = self.transport.enqueue_line(&encoded);
        }
    }
}

fn spawn_upstream_pump(
    process: Arc<ManagedProcess>,
    state: Arc<Mutex<UpstreamState>>,
    transport: Arc<StdioLineTransport>,
    mut incoming_rx: mpsc::Receiver<StdioIncoming>,
    roots_payload: Value,
    on_closed: impl FnOnce(String) + Send + 'static,
) -> JoinHandle<()> {
    let mut on_closed = Some(on_closed);

    tokio::spawn(async move {
        while let Some(frame) = incoming_rx.recv().await {
            match frame {
                StdioIncoming::Line(line) => {
                    let trimmed = line.trim();

                    if trimmed.is_empty() {
                        continue;
                    }

                    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
                        debug!("ignoring non-JSON line on shared Stdio MCP stdout");

                        continue;
                    };

                    dispatch_upstream_message(&state, &transport, &roots_payload, parsed);
                }
                StdioIncoming::OversizedFrame { dropped_bytes } => {
                    tracing::warn!(
                        dropped_bytes,
                        "dropped oversized JSON-RPC frame from shared Stdio MCP server"
                    );
                }
                StdioIncoming::Closed { error } => {
                    let base_reason =
                        error.unwrap_or_else(|| "Shared Stdio MCP server exited".to_string());

                    let reason =
                        append_stderr(base_reason, format_stderr_tail(&process.recent_stderr()));

                    fail_all_pending(&state, &reason);

                    if let Some(cb) = on_closed.take() {
                        cb(reason);
                    }

                    break;
                }
            }
        }
    })
}

fn dispatch_upstream_message(
    state: &Arc<Mutex<UpstreamState>>,
    transport: &Arc<StdioLineTransport>,
    roots_payload: &Value,
    message: Value,
) {
    let Some(obj) = message.as_object() else {
        return;
    };

    let method = obj.get("method").and_then(Value::as_str);
    let raw_id = obj.get("id");

    // Upstream notification (method without id).
    if let Some(method_name) = method
        && raw_id.is_none()
    {
        debug!(
            method = method_name,
            "received notification from shared Stdio MCP server"
        );

        return;
    }

    // Upstream server-initiated request (method + id).
    if let Some(method_name) = method
        && let Some(id_val) = raw_id
    {
        let reply = match method_name {
            "ping" => json_rpc_result(id_val.clone(), json!({})),
            "roots/list" => json_rpc_result(id_val.clone(), roots_payload.clone()),
            other => json_rpc_error(
                id_val.clone(),
                -32601,
                &format!("Method '{other}' is not supported by shared MCP proxy"),
            ),
        };

        if let Ok(encoded) = serde_json::to_string(&reply) {
            let _ = transport.enqueue_line(&encoded);
        }

        return;
    }

    // Response to an outgoing client request (id without method).
    if let Some(id_num) = raw_id.and_then(Value::as_i64) {
        let Some(waiter) = state.lock().pending.remove(&id_num) else {
            return;
        };

        if let Some(err_val) = obj.get("error") {
            let _ = waiter.send(RawJsonRpcReply::Error(err_val.clone()));
        } else {
            let result = obj.get("result").cloned().unwrap_or(Value::Null);

            let _ = waiter.send(RawJsonRpcReply::Result(result));
        }
    }
}

fn fail_all_pending(state: &Arc<Mutex<UpstreamState>>, reason: &str) {
    let mut guard = state.lock();

    guard.closed = true;

    if guard.close_reason.is_none() {
        guard.close_reason = Some(reason.to_string());
    }

    guard.inflight_by_client_id.clear();

    for (_, waiter) in guard.pending.drain() {
        let _ = waiter.send(RawJsonRpcReply::TransportClosed(reason.to_string()));
    }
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
