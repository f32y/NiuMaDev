use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http::header::{CONTENT_TYPE, COOKIE, HeaderValue, ORIGIN, SET_COOKIE};
use parking_lot::Mutex;
use reqwest::Client as HttpClient;
use reqwest::redirect::Policy as RedirectPolicy;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::debug;
use url::Url;
use uuid::Uuid;

use crate::error::RuntimeError;

pub const DSH_REMOTE_STREAM_MUX_PATH: &str = "/api/remote.mux";
pub const DEFAULT_DSH_HTTP_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_DSH_FRAME_BYTES: usize = 80 * 1024 * 1024;

const WS_WRITE_QUEUE_CAPACITY: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    pub scheme: String,
    pub host_port: String,
    pub host_header: String,
    pub base_url: String,
    pub path_and_query: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshSessionAuth {
    pub base_url: String,
    pub host_port: String,
    pub host_header: String,
    pub auth_cookie: String,
}

#[derive(Clone, Debug)]
pub struct DshRpcError {
    pub code: String,
    pub message: String,
    pub details: Value,
}

impl DshRpcError {
    pub fn to_runtime_error(&self) -> RuntimeError {
        match self.code.as_str() {
            "gateway/not-found" | "session/not-found" => RuntimeError::not_found(&self.message),
            "session/attachment-invalid" | "gateway/invalid-request" => {
                RuntimeError::invalid_request(&self.message)
            }
            "gateway/unauthorized" | "auth/unauthorized" => {
                RuntimeError::auth_required(&self.message)
            }
            _ => RuntimeError::internal(&self.message),
        }
    }
}

pub enum DshStreamEvent {
    Item(Value),
    End,
    Error(DshRpcError),
}

struct MuxStreamState {
    closed: bool,
    streams: HashMap<String, mpsc::UnboundedSender<DshStreamEvent>>,
}

/// Handle for cancelling an open logical stream on `/api/remote.mux`.
pub struct DshStreamHandle {
    stream_id: String,
    cancelled: AtomicBool,
    mux_state: Arc<Mutex<MuxStreamState>>,
    ws_write_tx: mpsc::Sender<WsOutgoingFrame>,
}

impl DshStreamHandle {
    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    pub fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }

        let existed = {
            let mut guard = self.mux_state.lock();

            !guard.closed && guard.streams.remove(&self.stream_id).is_some()
        };

        if existed {
            let payload = json!({
                "type": "cancel",
                "streamId": self.stream_id,
            })
            .to_string();

            let _ = self.ws_write_tx.try_send(WsOutgoingFrame::Text(payload));
        }
    }
}

impl Drop for DshStreamHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

enum WsOutgoingFrame {
    Text(String),
    Pong(Bytes),
    Close,
}

/// Parses an HTTP(S) launch or base URL (`http://127.0.0.1:PORT/path?query`).
pub fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl, RuntimeError> {
    let trimmed = raw.trim();

    let url = Url::parse(trimmed).map_err(|err| {
        RuntimeError::invalid_request(format!("Invalid DSH URL '{trimmed}': {err}"))
    })?;

    let scheme = url.scheme();

    if scheme != "http" && scheme != "https" {
        return Err(RuntimeError::invalid_request(format!(
            "Unsupported DSH URL scheme: '{trimmed}'"
        )));
    }

    let Some(host) = url.host_str() else {
        return Err(RuntimeError::invalid_request(format!(
            "DSH URL missing host: '{trimmed}'"
        )));
    };

    let default_port = url.port_or_known_default().unwrap_or(80);
    let host_port = format!("{host}:{default_port}");

    let host_header = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };

    let base_url = format!("{scheme}://{host_header}");

    let path_and_query = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };

    Ok(ParsedHttpUrl {
        scheme: scheme.to_string(),
        host_port,
        host_header,
        base_url,
        path_and_query,
    })
}

/// Exchanges the one-time launch URL printed by `dsh --profile web` for the
/// `dsh-auth-*` HTTP session cookie accepted by `/api/*` and `/api/remote.mux`.
pub async fn exchange_dsh_launch_token(
    launch_url: &str,
    request_timeout: Duration,
) -> Result<DshSessionAuth, RuntimeError> {
    let parsed = parse_http_url(launch_url)?;

    if parsed.scheme != "http" {
        return Err(RuntimeError::unsupported(
            "Local DSH web handshake requires plain http:// loopback URL",
        ));
    }

    // Disable redirects so we capture the `Set-Cookie` header emitted on the 302 launch response,
    // and bypass system proxies so loopback traffic always connects directly.
    let client = HttpClient::builder()
        .no_proxy()
        .redirect(RedirectPolicy::none())
        .timeout(request_timeout)
        .build()
        .map_err(|err| RuntimeError::internal(format!("Failed building DSH HTTP client: {err}")))?;

    let target_url = format!("{}{}", parsed.base_url, parsed.path_and_query);

    let response = client.get(&target_url).send().await.map_err(|err| {
        RuntimeError::internal(format!("Failed connecting to DSH web server: {err}"))
    })?;

    let status = response.status().as_u16();

    let headers: Vec<(String, String)> = response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|val| val.to_str().ok())
        .map(|val| ("set-cookie".to_string(), val.to_string()))
        .collect();

    let auth_cookie = extract_dsh_auth_cookie(&headers).ok_or_else(|| {
        RuntimeError::internal(format!(
            "DeepSeek Harness authentication handshake failed (HTTP {status}: missing dsh-auth cookie)"
        ))
    })?;

    Ok(DshSessionAuth {
        base_url: parsed.base_url,
        host_port: parsed.host_port,
        host_header: parsed.host_header,
        auth_cookie,
    })
}

/// Transport client for `dsh --profile web`:
/// - HTTP POST `/api/<endpoint>` for unary RPCs and `$events/result`
/// - WebSocket `/api/remote.mux` for multiplexed logical streams (`$events`,
///   `session/control`, `session/follow`).
pub struct DshRpcClient {
    auth: DshSessionAuth,
    http_client: HttpClient,
    next_stream_id: AtomicU64,
    mux_state: Arc<Mutex<MuxStreamState>>,
    ws_write_tx: mpsc::Sender<WsOutgoingFrame>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    writer_task: Mutex<Option<JoinHandle<()>>>,
}

impl DshRpcClient {
    pub async fn connect(
        auth: DshSessionAuth,
        connect_timeout: Duration,
    ) -> Result<(Arc<Self>, mpsc::UnboundedReceiver<String>), RuntimeError> {
        let ws_scheme = if auth.base_url.starts_with("https://") {
            "wss"
        } else {
            "ws"
        };

        let ws_url = format!(
            "{ws_scheme}://{}{DSH_REMOTE_STREAM_MUX_PATH}",
            auth.host_header
        );

        let mut request = ws_url.into_client_request().map_err(|err| {
            RuntimeError::internal(format!("Failed building DSH WebSocket request: {err}"))
        })?;

        let origin_header = HeaderValue::from_str(&auth.base_url).map_err(|err| {
            RuntimeError::invalid_request(format!("Invalid DSH Origin header: {err}"))
        })?;

        let cookie_header = HeaderValue::from_str(&auth.auth_cookie).map_err(|err| {
            RuntimeError::invalid_request(format!("Invalid DSH Cookie header: {err}"))
        })?;

        request.headers_mut().insert(ORIGIN, origin_header);
        request.headers_mut().insert(COOKIE, cookie_header);

        let ws_config = WebSocketConfig::default()
            .max_message_size(Some(MAX_DSH_FRAME_BYTES))
            .max_frame_size(Some(MAX_DSH_FRAME_BYTES));

        let (ws_stream, _response) = timeout(
            connect_timeout,
            connect_async_with_config(request, Some(ws_config), false),
        )
        .await
        .map_err(|_| RuntimeError::internal("Timed out connecting to DSH stream mux"))?
        .map_err(|err| {
            RuntimeError::internal(format!("Failed to connect to DSH stream mux: {err}"))
        })?;

        let http_client = HttpClient::builder()
            .no_proxy()
            .timeout(DEFAULT_DSH_HTTP_TIMEOUT)
            .build()
            .map_err(|err| {
                RuntimeError::internal(format!("Failed building DSH RPC HTTP client: {err}"))
            })?;

        let (mut ws_sink, mut ws_incoming) = ws_stream.split();

        let (ws_write_tx, mut ws_write_rx) =
            mpsc::channel::<WsOutgoingFrame>(WS_WRITE_QUEUE_CAPACITY);

        let (closed_tx, closed_rx) = mpsc::unbounded_channel::<String>();

        let mux_state = Arc::new(Mutex::new(MuxStreamState {
            closed: false,
            streams: HashMap::new(),
        }));

        let writer_mux_state = Arc::clone(&mux_state);
        let writer_closed_tx = closed_tx.clone();

        let writer_task = tokio::spawn(async move {
            while let Some(frame) = ws_write_rx.recv().await {
                let res = match frame {
                    WsOutgoingFrame::Text(text) => ws_sink.send(WsMessage::Text(text.into())).await,
                    WsOutgoingFrame::Pong(payload) => ws_sink.send(WsMessage::Pong(payload)).await,
                    WsOutgoingFrame::Close => {
                        let _ = ws_sink.send(WsMessage::Close(None)).await;
                        let _ = ws_sink.close().await;

                        break;
                    }
                };

                if let Err(err) = res {
                    let _ = ws_sink.close().await;

                    terminate_mux_streams(
                        &writer_mux_state,
                        &writer_closed_tx,
                        format!("DSH WebSocket write failed: {err}"),
                    );

                    break;
                }
            }
        });

        let reader_mux_state = Arc::clone(&mux_state);
        let reader_write_tx = ws_write_tx.clone();

        let reader_task = tokio::spawn(async move {
            let reason = loop {
                match ws_incoming.next().await {
                    Some(Ok(WsMessage::Text(text))) => {
                        dispatch_ws_text_frame(text.as_bytes(), &reader_mux_state);
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        let _ = reader_write_tx.try_send(WsOutgoingFrame::Pong(payload));
                    }
                    Some(Ok(WsMessage::Close(_))) | None => {
                        let _ = reader_write_tx.try_send(WsOutgoingFrame::Close);

                        break "DSH WebSocket stream mux closed by server".to_string();
                    }
                    Some(Ok(WsMessage::Pong(_) | WsMessage::Binary(_) | WsMessage::Frame(_))) => {}
                    Some(Err(err)) => {
                        break format!("DSH WebSocket read error: {err}");
                    }
                }

                if reader_mux_state.lock().closed {
                    break "DSH WebSocket client closed".to_string();
                }
            };

            terminate_mux_streams(&reader_mux_state, &closed_tx, reason);
        });

        let client = Arc::new(Self {
            auth,
            http_client,
            next_stream_id: AtomicU64::new(1),
            mux_state,
            ws_write_tx,
            reader_task: Mutex::new(Some(reader_task)),
            writer_task: Mutex::new(Some(writer_task)),
        });

        Ok((client, closed_rx))
    }

    pub fn is_closed(&self) -> bool {
        self.mux_state.lock().closed
    }

    pub fn base_url(&self) -> &str {
        &self.auth.base_url
    }

    pub async fn call(&self, endpoint: &str, args: Value) -> Result<Value, DshRpcError> {
        self.call_raw_payload(endpoint, json!({ "args": args }))
            .await
    }

    pub async fn call_raw_payload(
        &self,
        endpoint: &str,
        payload: Value,
    ) -> Result<Value, DshRpcError> {
        if self.is_closed() {
            return Err(DshRpcError {
                code: "gateway/closed".to_string(),
                message: format!("DeepSeek Harness RPC client is closed for '{endpoint}'"),
                details: Value::Null,
            });
        }

        let rpc_id = Uuid::new_v4().to_string();

        let body_json = json!({
            "type": "client-request",
            "rpcId": rpc_id,
            "method": endpoint,
            "payload": payload,
        });

        let body_bytes = serde_json::to_vec(&body_json).map_err(|err| DshRpcError {
            code: "gateway/encode".to_string(),
            message: format!("Failed serializing DSH RPC '{endpoint}': {err}"),
            details: Value::Null,
        })?;

        if body_bytes.len() > MAX_DSH_FRAME_BYTES {
            return Err(DshRpcError {
                code: "gateway/invalid-request".to_string(),
                message: format!(
                    "DSH RPC '{endpoint}' payload ({} bytes) exceeds {} byte limit",
                    body_bytes.len(),
                    MAX_DSH_FRAME_BYTES
                ),
                details: Value::Null,
            });
        }

        let url = format!("{}/api/{endpoint}", self.auth.base_url);

        let mut response = self
            .http_client
            .post(&url)
            .header(ORIGIN, &self.auth.base_url)
            .header(COOKIE, &self.auth.auth_cookie)
            .header(CONTENT_TYPE, "application/json")
            .body(body_bytes)
            .send()
            .await
            .map_err(|err| {
                if err.is_timeout() {
                    DshRpcError {
                        code: "gateway/timeout".to_string(),
                        message: format!("Timed out calling DSH RPC '{endpoint}': {err}"),
                        details: Value::Null,
                    }
                } else {
                    DshRpcError {
                        code: "gateway/io".to_string(),
                        message: format!("Failed calling DSH RPC '{endpoint}': {err}"),
                        details: Value::Null,
                    }
                }
            })?;

        let status = response.status().as_u16();

        if !(200..300).contains(&status) {
            return Err(DshRpcError {
                code: "gateway/http".to_string(),
                message: format!("DeepSeek Harness RPC '{endpoint}' failed with HTTP {status}"),
                details: Value::Null,
            });
        }

        let mut response_body = Vec::new();

        while let Some(chunk) = response.chunk().await.map_err(|err| DshRpcError {
            code: "gateway/io".to_string(),
            message: format!("Failed reading DSH RPC '{endpoint}' response: {err}"),
            details: Value::Null,
        })? {
            if response_body.len().saturating_add(chunk.len()) > MAX_DSH_FRAME_BYTES {
                return Err(DshRpcError {
                    code: "gateway/io".to_string(),
                    message: format!("DSH RPC '{endpoint}' response exceeded byte cap"),
                    details: Value::Null,
                });
            }

            response_body.extend_from_slice(&chunk);
        }

        let parsed: Value = serde_json::from_slice(&response_body).map_err(|err| DshRpcError {
            code: "gateway/decode".to_string(),
            message: format!("Invalid JSON body from DSH RPC '{endpoint}': {err}"),
            details: Value::Null,
        })?;

        let valid_header = parsed.get("type").and_then(Value::as_str) == Some("server-response")
            && parsed.get("rpcId").and_then(Value::as_str) == Some(rpc_id.as_str());

        if !valid_header {
            return Err(DshRpcError {
                code: "gateway/invalid-response".to_string(),
                message: format!("DSH RPC '{endpoint}' returned an invalid response body"),
                details: Value::Null,
            });
        }

        let result_obj = parsed
            .get("result")
            .and_then(Value::as_object)
            .ok_or_else(|| DshRpcError {
                code: "gateway/invalid-response".to_string(),
                message: format!("DSH RPC '{endpoint}' missing result object"),
                details: Value::Null,
            })?;

        match result_obj.get("ok").and_then(Value::as_bool) {
            Some(true) => Ok(result_obj.get("value").cloned().unwrap_or(Value::Null)),
            Some(false) => {
                let err_obj = result_obj.get("error").and_then(Value::as_object);

                let code = err_obj
                    .and_then(|o| o.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("gateway/internal")
                    .to_string();

                let message = err_obj
                    .and_then(|o| o.get("message"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        format!("DeepSeek Harness RPC '{endpoint}' failed ({code})")
                    });

                let details = err_obj
                    .and_then(|o| o.get("details"))
                    .cloned()
                    .unwrap_or(Value::Null);

                Err(DshRpcError {
                    code,
                    message,
                    details,
                })
            }
            None => Err(DshRpcError {
                code: "gateway/invalid-response".to_string(),
                message: format!("DSH RPC '{endpoint}' missing result.ok boolean"),
                details: Value::Null,
            }),
        }
    }

    pub fn open_stream(
        &self,
        endpoint: &str,
        args: Value,
    ) -> Result<(DshStreamHandle, mpsc::UnboundedReceiver<DshStreamEvent>), RuntimeError> {
        let stream_num = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
        let stream_id = format!("s{stream_num}");
        let (tx, rx) = mpsc::unbounded_channel();

        {
            let mut guard = self.mux_state.lock();

            if guard.closed {
                return Err(RuntimeError::not_ready(format!(
                    "DSH WebSocket stream mux is closed for '{endpoint}'"
                )));
            }

            guard.streams.insert(stream_id.clone(), tx);
        }

        let frame = json!({
            "type": "open",
            "streamId": stream_id,
            "endpoint": endpoint,
            "payload": { "args": args },
        })
        .to_string();

        if self
            .ws_write_tx
            .try_send(WsOutgoingFrame::Text(frame))
            .is_err()
        {
            self.mux_state.lock().streams.remove(&stream_id);

            return Err(RuntimeError::not_ready(format!(
                "DSH WebSocket stream mux write queue is full or closed for '{endpoint}'"
            )));
        }

        let handle = DshStreamHandle {
            stream_id,
            cancelled: AtomicBool::new(false),
            mux_state: Arc::clone(&self.mux_state),
            ws_write_tx: self.ws_write_tx.clone(),
        };

        Ok((handle, rx))
    }

    pub async fn close(&self) {
        let active: Vec<mpsc::UnboundedSender<DshStreamEvent>> = {
            let mut guard = self.mux_state.lock();

            if guard.closed {
                return;
            }

            guard.closed = true;

            guard.streams.drain().map(|(_, tx)| tx).collect()
        };

        for tx in active {
            let _ = tx.send(DshStreamEvent::End);
        }

        let _ = self.ws_write_tx.try_send(WsOutgoingFrame::Close);

        let reader = self.reader_task.lock().take();

        if let Some(handle) = reader {
            handle.abort();
        }

        let writer = self.writer_task.lock().take();

        if let Some(handle) = writer {
            let _ = timeout(Duration::from_millis(300), handle).await;
        }
    }
}

pub fn extract_dsh_auth_cookie(headers: &[(String, String)]) -> Option<String> {
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }

        let first_pair = value.split(';').next().map(str::trim).unwrap_or("");

        if first_pair.starts_with("dsh-auth-") {
            return Some(first_pair.to_string());
        }
    }

    None
}

/// Computes the RFC 6455 `Sec-WebSocket-Accept` digest using `tungstenite`.
pub fn compute_ws_accept(ws_key: &str) -> String {
    derive_accept_key(ws_key.as_bytes())
}

fn terminate_mux_streams(
    mux_state: &Arc<Mutex<MuxStreamState>>,
    closed_tx: &mpsc::UnboundedSender<String>,
    reason: String,
) {
    let pending: Vec<mpsc::UnboundedSender<DshStreamEvent>> = {
        let mut guard = mux_state.lock();

        if guard.closed {
            return;
        }

        guard.closed = true;

        guard.streams.drain().map(|(_, tx)| tx).collect()
    };

    for tx in pending {
        let _ = tx.send(DshStreamEvent::Error(DshRpcError {
            code: "gateway/disconnected".to_string(),
            message: reason.clone(),
            details: Value::Null,
        }));
    }

    let _ = closed_tx.send(reason);
}

fn dispatch_ws_text_frame(payload: &[u8], mux_state: &Arc<Mutex<MuxStreamState>>) {
    let Ok(parsed) = serde_json::from_slice::<Value>(payload) else {
        debug!("Ignoring non-JSON text frame on DSH WebSocket stream mux");

        return;
    };

    let Some(obj) = parsed.as_object() else {
        return;
    };

    let Some(frame_type) = obj.get("type").and_then(Value::as_str) else {
        return;
    };

    let Some(stream_id) = obj.get("streamId").and_then(Value::as_str) else {
        return;
    };

    match frame_type {
        "item" => {
            let sender = mux_state.lock().streams.get(stream_id).cloned();

            if let Some(tx) = sender {
                let value = obj.get("value").cloned().unwrap_or(Value::Null);
                let _ = tx.send(DshStreamEvent::Item(value));
            }
        }
        "end" => {
            let sender = mux_state.lock().streams.remove(stream_id);

            if let Some(tx) = sender {
                let _ = tx.send(DshStreamEvent::End);
            }
        }
        "error" => {
            let sender = mux_state.lock().streams.remove(stream_id);

            if let Some(tx) = sender {
                let err_obj = obj.get("error").and_then(Value::as_object);

                let code = err_obj
                    .and_then(|o| o.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("gateway/internal")
                    .to_string();

                let message = err_obj
                    .and_then(|o| o.get("message"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Stream '{stream_id}' failed ({code})"));

                let details = err_obj
                    .and_then(|o| o.get("details"))
                    .cloned()
                    .unwrap_or(Value::Null);

                let _ = tx.send(DshStreamEvent::Error(DshRpcError {
                    code,
                    message,
                    details,
                }));
            }
        }
        _ => {}
    }
}
