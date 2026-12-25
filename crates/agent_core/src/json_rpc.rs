use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::agent_client::BoxFuture;
use crate::error::ChatError;
use crate::stdio_transport::{StdioIncoming, StdioLineTransport, WriteCancelToken};

pub const DEFAULT_JSON_RPC_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum JsonRpcId {
    Number(i64),
    Text(String),
}

impl JsonRpcId {
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Number(n) => n.as_i64().map(Self::Number),
            Value::String(s) => Some(Self::Text(s.clone())),
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Number(n) => Value::Number((*n).into()),
            Self::Text(s) => Value::String(s.clone()),
        }
    }
}

/// One-shot responder for answering a server-initiated JSON-RPC 2.0 request.
pub struct JsonRpcResponder {
    id: JsonRpcId,
    transport: Arc<StdioLineTransport>,
    responded: AtomicBool,
}

impl JsonRpcResponder {
    pub fn respond_ok(&self, result: Value) -> Result<(), ChatError> {
        if self.responded.swap(true, Ordering::SeqCst) {
            return Ok(());
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": self.id.to_value(),
            "result": result,
        });
        let encoded = serde_json::to_string(&payload)?;
        let _ = self.transport.enqueue_line(&encoded)?;

        Ok(())
    }

    pub fn respond_error(&self, code: i32, message: &str) -> Result<(), ChatError> {
        if self.responded.swap(true, Ordering::SeqCst) {
            return Ok(());
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": self.id.to_value(),
            "error": {
                "code": code,
                "message": message,
            }
        });
        let encoded = serde_json::to_string(&payload)?;
        let _ = self.transport.enqueue_line(&encoded)?;

        Ok(())
    }
}

pub enum JsonRpcEvent {
    Notification {
        method: String,
        params: Value,
    },
    ServerRequest {
        id: JsonRpcId,
        method: String,
        params: Value,
        responder: JsonRpcResponder,
    },
    Closed {
        reason: String,
    },
}

pub enum JsonRpcRawReply {
    Result(Value),
    Error(Value),
    WriteFailed(ChatError),
    TransportClosed(String),
    TimedOut,
}

pub struct PendingRawJsonRpcCall {
    pub id: i64,
    pub cancel_token: WriteCancelToken,
    pub response: BoxFuture<'static, JsonRpcRawReply>,
}

pub struct PendingJsonRpcCall {
    pub cancel_token: WriteCancelToken,
    pub response: BoxFuture<'static, Result<Value, ChatError>>,
}

struct JsonRpcState {
    pending: HashMap<i64, oneshot::Sender<JsonRpcRawReply>>,
    closed: bool,
    close_reason: Option<String>,
}

/// Bidirectional JSON-RPC 2.0 client layered over `StdioLineTransport`, supporting
/// cancellable queued requests, per-request timeouts, notifications, and server requests.
pub struct JsonRpcClient {
    transport: Arc<StdioLineTransport>,
    next_id: AtomicU64,
    state: Arc<Mutex<JsonRpcState>>,
    pump_task: Mutex<Option<JoinHandle<()>>>,
}

impl JsonRpcClient {
    pub fn start(
        transport: Arc<StdioLineTransport>,
        mut incoming_rx: mpsc::Receiver<StdioIncoming>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<JsonRpcEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();

        let state = Arc::new(Mutex::new(JsonRpcState {
            pending: HashMap::new(),
            closed: false,
            close_reason: None,
        }));
        let pump_state = Arc::clone(&state);
        let pump_transport = Arc::clone(&transport);

        let pump_task = tokio::spawn(async move {
            while let Some(frame) = incoming_rx.recv().await {
                match frame {
                    StdioIncoming::Line(line) => {
                        let trimmed = line.trim();

                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
                            tracing::debug!("Ignoring non-JSON line on JSON-RPC stream");
                            continue;
                        };

                        dispatch_json_rpc_message(&pump_state, &pump_transport, &events_tx, parsed);
                    }
                    StdioIncoming::OversizedFrame { dropped_bytes } => {
                        tracing::warn!(
                            dropped_bytes,
                            "Dropped oversized JSON-RPC frame exceeding transport limit"
                        );
                    }
                    StdioIncoming::Closed { error } => {
                        let reason =
                            error.unwrap_or_else(|| "JSON-RPC peer disconnected".to_string());
                        fail_all_pending(&pump_state, &reason);
                        let _ = events_tx.send(JsonRpcEvent::Closed { reason });
                        break;
                    }
                }
            }
        });

        let client = Arc::new(Self {
            transport,
            next_id: AtomicU64::new(1),
            state,
            pump_task: Mutex::new(Some(pump_task)),
        });

        (client, events_rx)
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().closed
    }

    pub fn closed_reason(&self) -> Option<String> {
        self.state.lock().close_reason.clone()
    }

    pub fn transport(&self) -> &Arc<StdioLineTransport> {
        &self.transport
    }

    pub fn cancel_pending(&self, id: i64) {
        self.state.lock().pending.remove(&id);
    }

    /// Sends a JSON-RPC 2.0 notification without expecting a response.
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), ChatError> {
        let payload = if params.is_null() {
            json!({
                "jsonrpc": "2.0",
                "method": method,
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            })
        };

        let encoded = serde_json::to_string(&payload)?;
        self.transport.write_line(&encoded).await
    }

    /// Enqueues a JSON-RPC 2.0 request and preserves the lossless JSON-RPC `error` payload,
    /// transport closure reason, or timeout status.
    pub fn enqueue_raw_request(
        &self,
        method: &str,
        params: Value,
        request_timeout: Duration,
    ) -> Result<PendingRawJsonRpcCall, ChatError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) as i64;

        let payload = if params.is_null() {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            })
        };

        let encoded = serde_json::to_string(&payload)?;
        let (resp_tx, resp_rx) = oneshot::channel();

        {
            let mut guard = self.state.lock();

            if guard.closed {
                let reason = guard
                    .close_reason
                    .clone()
                    .unwrap_or_else(|| "JSON-RPC client is closed".to_string());
                return Err(ChatError::not_ready(reason));
            }

            guard.pending.insert(id, resp_tx);
        }

        let ticket = match self.transport.enqueue_line(&encoded) {
            Ok(ticket) => ticket,
            Err(error) => {
                self.state.lock().pending.remove(&id);
                return Err(error);
            }
        };

        let cancel_token = ticket.cancel_token.clone();
        let state_ref = Arc::clone(&self.state);

        let response = Box::pin(async move {
            let write_outcome = match ticket.completion.await {
                Ok(inner) => inner,
                Err(_) => Err(ChatError::not_ready(
                    "JSON-RPC writer closed before sending request",
                )),
            };

            if let Err(error) = write_outcome {
                state_ref.lock().pending.remove(&id);
                return JsonRpcRawReply::WriteFailed(error);
            }

            match timeout(request_timeout, resp_rx).await {
                Ok(Ok(reply)) => reply,
                Ok(Err(_)) => {
                    let reason = state_ref
                        .lock()
                        .close_reason
                        .clone()
                        .unwrap_or_else(|| "JSON-RPC connection closed".to_string());
                    JsonRpcRawReply::TransportClosed(reason)
                }
                Err(_) => {
                    state_ref.lock().pending.remove(&id);
                    JsonRpcRawReply::TimedOut
                }
            }
        });

        Ok(PendingRawJsonRpcCall {
            id,
            cancel_token,
            response,
        })
    }

    /// Enqueues a JSON-RPC 2.0 request and returns both a `WriteCancelToken` (to cancel
    /// before transmission) and a future resolving to the JSON-RPC `result`.
    pub fn enqueue_request(
        &self,
        method: &str,
        params: Value,
        request_timeout: Duration,
    ) -> Result<PendingJsonRpcCall, ChatError> {
        let raw_call = self.enqueue_raw_request(method, params, request_timeout)?;
        let method_owned = method.to_string();

        let response = Box::pin(async move {
            match raw_call.response.await {
                JsonRpcRawReply::Result(result) => Ok(result),
                JsonRpcRawReply::Error(err_val) => Err(raw_error_to_chat_error(&err_val)),
                JsonRpcRawReply::WriteFailed(err) => Err(err),
                JsonRpcRawReply::TransportClosed(reason) => Err(ChatError::not_ready(reason)),
                JsonRpcRawReply::TimedOut => Err(ChatError::internal(format!(
                    "Timed out waiting for JSON-RPC response to '{method_owned}'"
                ))),
            }
        });

        Ok(PendingJsonRpcCall {
            cancel_token: raw_call.cancel_token,
            response,
        })
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        request_timeout: Duration,
    ) -> Result<Value, ChatError> {
        let call = self.enqueue_request(method, params, request_timeout)?;
        call.response.await
    }

    pub async fn close(&self) {
        fail_all_pending(&self.state, "JSON-RPC client closed");
        let pump = self.pump_task.lock().take();
        if let Some(handle) = pump {
            handle.abort();
        }
        self.transport.close().await;
    }
}

impl Drop for JsonRpcClient {
    fn drop(&mut self) {
        fail_all_pending(&self.state, "JSON-RPC client dropped");
        if let Some(handle) = self.pump_task.get_mut().take() {
            handle.abort();
        }
    }
}

fn dispatch_json_rpc_message(
    state: &Arc<Mutex<JsonRpcState>>,
    transport: &Arc<StdioLineTransport>,
    events_tx: &mpsc::UnboundedSender<JsonRpcEvent>,
    message: Value,
) {
    let Some(obj) = message.as_object() else {
        return;
    };

    let method = obj.get("method").and_then(Value::as_str);
    let raw_id = obj.get("id");

    // Incoming notification (method without id).
    if let Some(method_name) = method
        && raw_id.is_none()
    {
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let _ = events_tx.send(JsonRpcEvent::Notification {
            method: method_name.to_string(),
            params,
        });
        return;
    }

    // Incoming server-initiated request (method + id).
    if let Some(method_name) = method
        && let Some(id_val) = raw_id
        && let Some(id) = JsonRpcId::from_value(id_val)
    {
        let params = obj.get("params").cloned().unwrap_or(Value::Null);

        let responder = JsonRpcResponder {
            id: id.clone(),
            transport: Arc::clone(transport),
            responded: AtomicBool::new(false),
        };

        let _ = events_tx.send(JsonRpcEvent::ServerRequest {
            id,
            method: method_name.to_string(),
            params,
            responder,
        });

        return;
    }

    // Response to an outgoing client request (id without method).
    if let Some(id_num) = raw_id.and_then(Value::as_i64) {
        let Some(waiter) = state.lock().pending.remove(&id_num) else {
            return;
        };

        if let Some(err_val) = obj.get("error") {
            let _ = waiter.send(JsonRpcRawReply::Error(err_val.clone()));
        } else {
            let result = obj.get("result").cloned().unwrap_or(Value::Null);
            let _ = waiter.send(JsonRpcRawReply::Result(result));
        }
    }
}

fn raw_error_to_chat_error(err_val: &Value) -> ChatError {
    let err_obj = err_val.as_object();
    let code = err_obj
        .and_then(|obj| obj.get("code"))
        .and_then(Value::as_i64)
        .unwrap_or(-32603);
    let msg = err_obj
        .and_then(|obj| obj.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("JSON-RPC request failed");

    if code == -32601 {
        ChatError::unsupported(msg)
    } else if code == -32602 {
        ChatError::invalid_request(msg)
    } else {
        ChatError::internal(format!("JSON-RPC error ({code}): {msg}"))
    }
}

fn fail_all_pending(state: &Arc<Mutex<JsonRpcState>>, reason: &str) {
    let mut guard = state.lock();
    guard.closed = true;

    if guard.close_reason.is_none() {
        guard.close_reason = Some(reason.to_string());
    }

    for (_, waiter) in guard.pending.drain() {
        let _ = waiter.send(JsonRpcRawReply::TransportClosed(reason.to_string()));
    }
}
