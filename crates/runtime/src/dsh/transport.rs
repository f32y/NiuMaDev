use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use crate::error::RuntimeError;

pub const DSH_REMOTE_STREAM_MUX_PATH: &str = "/api/remote.mux";
pub const DEFAULT_DSH_HTTP_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_DSH_FRAME_BYTES: usize = 80 * 1024 * 1024;

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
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
    Pong(Vec<u8>),
    Close,
}

/// Parses an HTTP(S) launch or base URL (`http://127.0.0.1:PORT/path?query`).
pub fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl, RuntimeError> {
    let trimmed = raw.trim();

    let (scheme, rest, default_port) = if let Some(after) = trimmed.strip_prefix("http://") {
        ("http".to_string(), after, 80_u16)
    } else if let Some(after) = trimmed.strip_prefix("https://") {
        ("https".to_string(), after, 443_u16)
    } else {
        return Err(RuntimeError::invalid_request(format!(
            "Unsupported DSH URL scheme: '{trimmed}'"
        )));
    };

    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let tail = &rest[idx..];

            let pq = if tail.starts_with('?') {
                format!("/{tail}")
            } else {
                tail.to_string()
            };

            (&rest[..idx], pq)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() {
        return Err(RuntimeError::invalid_request(format!(
            "DSH URL missing host: '{trimmed}'"
        )));
    }

    let host_port = if authority.starts_with('[') {
        if authority.contains("]:") {
            authority.to_string()
        } else {
            format!("{authority}:{default_port}")
        }
    } else if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:{default_port}")
    };

    let base_url = format!("{scheme}://{authority}");

    Ok(ParsedHttpUrl {
        scheme,
        host_port,
        host_header: authority.to_string(),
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

    let mut stream = timeout(request_timeout, TcpStream::connect(&parsed.host_port))
        .await
        .map_err(|_| RuntimeError::internal("Timed out connecting to DSH web server"))?
        .map_err(|err| {
            RuntimeError::internal(format!("Failed connecting to DSH web server: {err}"))
        })?;

    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        parsed.path_and_query, parsed.host_header
    );

    timeout(request_timeout, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| RuntimeError::internal("Timed out sending DSH auth request"))??;

    timeout(request_timeout, stream.flush())
        .await
        .map_err(|_| RuntimeError::internal("Timed out flushing DSH auth request"))??;

    let mut reader = BufReader::new(stream);

    let response = timeout(request_timeout, read_http_response(&mut reader, false))
        .await
        .map_err(|_| RuntimeError::internal("Timed out waiting for DSH auth response"))??;

    let auth_cookie = extract_dsh_auth_cookie(&response.headers).ok_or_else(|| {
        RuntimeError::internal(format!(
            "DeepSeek Harness authentication handshake failed (HTTP {}: missing dsh-auth cookie)",
            response.status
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
        let mut stream = timeout(connect_timeout, TcpStream::connect(&auth.host_port))
            .await
            .map_err(|_| RuntimeError::internal("Timed out connecting to DSH stream mux"))?
            .map_err(|err| {
                RuntimeError::internal(format!("Failed to connect to DSH stream mux: {err}"))
            })?;

        let mut nonce = [0_u8; 16];

        getrandom::fill(&mut nonce)
            .map_err(|err| RuntimeError::internal(format!("RNG failed for WS key: {err}")))?;

        let ws_key = BASE64_STANDARD.encode(nonce);
        let expected_accept = compute_ws_accept(&ws_key);

        let handshake = format!(
            "GET {DSH_REMOTE_STREAM_MUX_PATH} HTTP/1.1\r\n\
             Host: {}\r\n\
             Origin: {}\r\n\
             Cookie: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            auth.host_header, auth.base_url, auth.auth_cookie
        );

        timeout(connect_timeout, stream.write_all(handshake.as_bytes()))
            .await
            .map_err(|_| RuntimeError::internal("Timed out writing DSH WS handshake"))??;

        timeout(connect_timeout, stream.flush())
            .await
            .map_err(|_| RuntimeError::internal("Timed out flushing DSH WS handshake"))??;

        let (read_half, write_half) = stream.into_split();

        let mut reader = BufReader::new(read_half);

        let head = timeout(connect_timeout, read_http_head(&mut reader))
            .await
            .map_err(|_| RuntimeError::internal("Timed out awaiting DSH WS upgrade response"))??;

        if head.status != 101 {
            return Err(RuntimeError::internal(format!(
                "DSH WebSocket upgrade rejected with HTTP {}",
                head.status
            )));
        }

        let accept = head
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-accept"))
            .map(|(_, val)| val.trim());

        if accept != Some(expected_accept.as_str()) {
            return Err(RuntimeError::internal(
                "DSH WebSocket upgrade returned invalid Sec-WebSocket-Accept header",
            ));
        }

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
            let mut writer = write_half;

            while let Some(frame) = ws_write_rx.recv().await {
                let res = match frame {
                    WsOutgoingFrame::Text(text) => {
                        write_ws_client_frame(&mut writer, 0x1, text.as_bytes()).await
                    }
                    WsOutgoingFrame::Pong(payload) => {
                        write_ws_client_frame(&mut writer, 0xA, &payload).await
                    }
                    WsOutgoingFrame::Close => {
                        let _ = write_ws_client_frame(&mut writer, 0x8, &[]).await;
                        let _ = writer.shutdown().await;

                        break;
                    }
                };

                if let Err(err) = res {
                    let _ = writer.shutdown().await;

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
            let reason = run_ws_reader_loop(&mut reader, &reader_mux_state, &reader_write_tx).await;

            terminate_mux_streams(&reader_mux_state, &closed_tx, reason);
        });

        let client = Arc::new(Self {
            auth,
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

        let mut stream = timeout(
            DEFAULT_DSH_HTTP_TIMEOUT,
            TcpStream::connect(&self.auth.host_port),
        )
        .await
        .map_err(|_| DshRpcError {
            code: "gateway/timeout".to_string(),
            message: format!("Timed out connecting for DSH RPC '{endpoint}'"),
            details: Value::Null,
        })?
        .map_err(|err| DshRpcError {
            code: "gateway/io".to_string(),
            message: format!("Failed connecting for DSH RPC '{endpoint}': {err}"),
            details: Value::Null,
        })?;

        let header = format!(
            "POST /api/{endpoint} HTTP/1.1\r\n\
             Host: {}\r\n\
             Origin: {}\r\n\
             Cookie: {}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            self.auth.host_header,
            self.auth.base_url,
            self.auth.auth_cookie,
            body_bytes.len()
        );

        timeout(DEFAULT_DSH_HTTP_TIMEOUT, async {
            stream.write_all(header.as_bytes()).await?;
            stream.write_all(&body_bytes).await?;

            stream.flush().await
        })
        .await
        .map_err(|_| DshRpcError {
            code: "gateway/timeout".to_string(),
            message: format!("Timed out sending DSH RPC '{endpoint}'"),
            details: Value::Null,
        })?
        .map_err(|err| DshRpcError {
            code: "gateway/io".to_string(),
            message: format!("Failed writing DSH RPC '{endpoint}': {err}"),
            details: Value::Null,
        })?;

        let mut reader = BufReader::new(stream);

        let response = timeout(
            DEFAULT_DSH_HTTP_TIMEOUT,
            read_http_response(&mut reader, true),
        )
        .await
        .map_err(|_| DshRpcError {
            code: "gateway/timeout".to_string(),
            message: format!("Timed out waiting for DSH RPC '{endpoint}' response"),
            details: Value::Null,
        })?
        .map_err(|err| DshRpcError {
            code: "gateway/io".to_string(),
            message: err.to_string(),
            details: Value::Null,
        })?;

        if !(200..300).contains(&response.status) {
            return Err(DshRpcError {
                code: "gateway/http".to_string(),
                message: format!(
                    "DeepSeek Harness RPC '{endpoint}' failed with HTTP {}",
                    response.status
                ),
                details: Value::Null,
            });
        }

        let parsed: Value = serde_json::from_slice(&response.body).map_err(|err| DshRpcError {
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

struct HttpHead {
    status: u16,
    headers: Vec<(String, String)>,
}

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

async fn read_http_head<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<HttpHead, RuntimeError> {
    let mut status_line = String::new();

    let read = reader.read_line(&mut status_line).await?;

    if read == 0 {
        return Err(RuntimeError::internal(
            "HTTP connection closed before status line",
        ));
    }

    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|tok| tok.parse::<u16>().ok())
        .ok_or_else(|| {
            RuntimeError::internal(format!(
                "Malformed HTTP status line: '{}'",
                status_line.trim()
            ))
        })?;

    let mut headers = Vec::new();
    let mut total_bytes = read;

    loop {
        let mut line = String::new();

        let n = reader.read_line(&mut line).await?;

        if n == 0 {
            break;
        }

        total_bytes += n;

        if total_bytes > MAX_HTTP_HEADER_BYTES {
            return Err(RuntimeError::internal("HTTP response headers too large"));
        }

        let trimmed = line.trim_end_matches(['\r', '\n']);

        if trimmed.is_empty() {
            break;
        }

        if let Some((name, value)) = trimmed.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }

    Ok(HttpHead { status, headers })
}

async fn read_http_response<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    read_body: bool,
) -> Result<HttpResponse, RuntimeError> {
    let head = read_http_head(reader).await?;

    if !read_body {
        return Ok(HttpResponse {
            status: head.status,
            headers: head.headers,
            body: Vec::new(),
        });
    }

    let is_chunked = head.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
    });

    let body = if is_chunked {
        read_chunked_body(reader).await?
    } else if let Some(len) = head
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, val)| val.parse::<usize>().ok())
    {
        if len > MAX_DSH_FRAME_BYTES {
            return Err(RuntimeError::internal(format!(
                "HTTP response body ({len} bytes) exceeds limit"
            )));
        }

        let mut buf = vec![0_u8; len];

        reader.read_exact(&mut buf).await?;

        buf
    } else {
        let mut buf = Vec::new();
        let mut limited = reader.take((MAX_DSH_FRAME_BYTES as u64) + 1);

        limited.read_to_end(&mut buf).await?;

        if buf.len() > MAX_DSH_FRAME_BYTES {
            return Err(RuntimeError::internal(
                "HTTP response body exceeds maximum frame size",
            ));
        }

        buf
    };

    Ok(HttpResponse {
        status: head.status,
        headers: head.headers,
        body,
    })
}

async fn read_chunked_body<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Vec<u8>, RuntimeError> {
    let mut out = Vec::new();

    loop {
        let mut size_line = String::new();

        let n = reader.read_line(&mut size_line).await?;

        if n == 0 {
            return Err(RuntimeError::internal(
                "Unexpected EOF reading chunked HTTP body",
            ));
        }

        let hex_size = size_line.trim().split(';').next().unwrap_or("").trim();

        let chunk_len = usize::from_str_radix(hex_size, 16)
            .map_err(|_| RuntimeError::internal(format!("Invalid HTTP chunk size '{hex_size}'")))?;

        if chunk_len == 0 {
            // Drain trailing CRLF / optional trailers.
            let mut trailer = String::new();

            loop {
                trailer.clear();

                let r = reader.read_line(&mut trailer).await?;

                if r == 0 || trailer.trim().is_empty() {
                    break;
                }
            }

            break;
        }

        if out.len().saturating_add(chunk_len) > MAX_DSH_FRAME_BYTES {
            return Err(RuntimeError::internal(
                "Chunked HTTP response exceeds maximum frame size",
            ));
        }

        let start = out.len();

        out.resize(start + chunk_len, 0);
        reader.read_exact(&mut out[start..]).await?;

        let mut crlf = [0_u8; 2];

        reader.read_exact(&mut crlf).await?;
    }

    Ok(out)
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

async fn run_ws_reader_loop<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    mux_state: &Arc<Mutex<MuxStreamState>>,
    ws_write_tx: &mpsc::Sender<WsOutgoingFrame>,
) -> String {
    let mut message_buf: Vec<u8> = Vec::new();
    let mut message_opcode: Option<u8> = None;

    loop {
        let frame = match read_ws_frame(reader).await {
            Ok(frame) => frame,
            Err(reason) => return reason,
        };

        match frame.opcode {
            0x8 => {
                // Close frame.
                let _ = ws_write_tx.try_send(WsOutgoingFrame::Close);

                return "DSH WebSocket stream mux closed by server".to_string();
            }
            0x9 => {
                // Ping -> reply with Pong echoing the same payload.
                let _ = ws_write_tx.try_send(WsOutgoingFrame::Pong(frame.payload));
            }
            0xA => {
                // Pong -> ignore.
            }
            0x1 | 0x2 => {
                message_buf.clear();

                if frame.fin {
                    if frame.opcode == 0x1 {
                        dispatch_ws_text_frame(&frame.payload, mux_state);
                    }
                } else {
                    message_opcode = Some(frame.opcode);

                    message_buf.extend_from_slice(&frame.payload);
                }
            }
            0x0 => {
                if let Some(opcode) = message_opcode {
                    if message_buf.len().saturating_add(frame.payload.len()) > MAX_DSH_FRAME_BYTES {
                        return "DSH WebSocket fragmented message exceeded frame cap".to_string();
                    }

                    message_buf.extend_from_slice(&frame.payload);

                    if frame.fin {
                        if opcode == 0x1 {
                            dispatch_ws_text_frame(&message_buf, mux_state);
                        }

                        message_buf.clear();

                        message_opcode = None;
                    }
                }
            }
            _ => {}
        }

        if mux_state.lock().closed {
            return "DSH WebSocket client closed".to_string();
        }
    }
}

fn dispatch_ws_text_frame(payload: &[u8], mux_state: &Arc<Mutex<MuxStreamState>>) {
    let Ok(parsed) = serde_json::from_slice::<Value>(payload) else {
        tracing::debug!("Ignoring non-JSON text frame on DSH WebSocket stream mux");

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

struct WsFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

async fn read_ws_frame<R: AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<WsFrame, String> {
    let mut header = [0_u8; 2];

    reader
        .read_exact(&mut header)
        .await
        .map_err(|err| format!("DSH WebSocket disconnected: {err}"))?;

    let fin = (header[0] & 0x80) != 0;
    let opcode = header[0] & 0x0F;
    let masked = (header[1] & 0x80) != 0;
    let len_code = header[1] & 0x7F;

    let payload_len: usize = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0_u8; 2];

            reader
                .read_exact(&mut ext)
                .await
                .map_err(|err| format!("DSH WebSocket read error: {err}"))?;

            usize::from(u16::from_be_bytes(ext))
        }
        127 => {
            let mut ext = [0_u8; 8];

            reader
                .read_exact(&mut ext)
                .await
                .map_err(|err| format!("DSH WebSocket read error: {err}"))?;

            let raw_len = u64::from_be_bytes(ext);

            usize::try_from(raw_len)
                .map_err(|_| "DSH WebSocket payload length overflow".to_string())?
        }
        _ => return Err("Invalid WebSocket frame length code".to_string()),
    };

    if payload_len > MAX_DSH_FRAME_BYTES {
        return Err(format!(
            "DSH WebSocket frame ({payload_len} bytes) exceeds limit"
        ));
    }

    let mask_key = if masked {
        let mut mask = [0_u8; 4];

        reader
            .read_exact(&mut mask)
            .await
            .map_err(|err| format!("DSH WebSocket read error: {err}"))?;

        Some(mask)
    } else {
        None
    };

    let mut payload = vec![0_u8; payload_len];

    if payload_len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|err| format!("DSH WebSocket read error: {err}"))?;
    }

    if let Some(mask) = mask_key {
        for (idx, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[idx & 3];
        }
    }

    Ok(WsFrame {
        fin,
        opcode,
        payload,
    })
}

async fn write_ws_client_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> Result<(), io::Error> {
    let mut header = Vec::with_capacity(14);

    header.push(0x80 | (opcode & 0x0F));

    let len = payload.len();

    if len < 126 {
        header.push(0x80 | (len as u8));
    } else if len <= usize::from(u16::MAX) {
        header.push(0x80 | 126);
        header.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        header.push(0x80 | 127);
        header.extend_from_slice(&(len as u64).to_be_bytes());
    }

    let mut mask = [0_u8; 4];

    let _ = getrandom::fill(&mut mask);

    header.extend_from_slice(&mask);

    writer.write_all(&header).await?;

    if !payload.is_empty() {
        let mut masked = Vec::with_capacity(payload.len());

        for (idx, &byte) in payload.iter().enumerate() {
            masked.push(byte ^ mask[idx & 3]);
        }

        writer.write_all(&masked).await?;
    }

    writer.flush().await
}

/// Computes RFC 6455 `Sec-WebSocket-Accept` from `Sec-WebSocket-Key`.
pub fn compute_ws_accept(ws_key: &str) -> String {
    let mut input = Vec::with_capacity(ws_key.len() + WS_GUID.len());

    input.extend_from_slice(ws_key.trim().as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());

    let digest = sha1_digest(&input);

    BASE64_STANDARD.encode(digest)
}

/// FIPS 180-4 SHA-1 used exclusively for RFC 6455 WebSocket handshake verification.
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;

    let mut padded = data.to_vec();

    padded.push(0x80);

    while (padded.len() % 64) != 56 {
        padded.push(0);
    }

    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0_u32; 80];

        for (word, raw) in w.iter_mut().take(16).zip(chunk.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*raw);
        }

        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;

        for (i, &word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999_u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1_u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6_u32),
            };

            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);

            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0_u8; 20];

    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());

    out
}
