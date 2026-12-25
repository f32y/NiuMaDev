//! Shared loopback HTTP transport, Bearer auth, Host validation, and JSON-RPC 2.0 helpers
//! used by both the built-in MCP server and the shared MCP gateway/proxy.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as HttpBody, Incoming};
use hyper::server::conn::http1::Builder as Http1ServerBuilder;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use nmd_agent_core::error::ChatError;
use parking_lot::Mutex;
use reqwest::Client as HttpClient;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use url::Url;

pub const MAX_MCP_REQUEST_BODY_BYTES: usize = 1024 * 1024;

pub(crate) const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
pub(crate) const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct ParsedJsonRpcMessage<'a> {
    pub(crate) id: Option<Value>,
    pub(crate) method: &'a str,
    pub(crate) params: Option<&'a Value>,
}

#[derive(Clone, Copy)]
pub(crate) struct LoopbackServerConfig {
    pub(crate) max_header_bytes: usize,
    pub(crate) connection_timeout: Option<Duration>,
}

/// Loopback-only HTTP/1.1 server with Origin/Host protection and graceful accept-loop shutdown,
/// shared by `BuiltinMcpServer` and `SharedMcpHttpGateway`.
pub(crate) struct LoopbackMcpHttpServer {
    port: u16,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl LoopbackMcpHttpServer {
    pub(crate) async fn start<F, Fut>(
        config: LoopbackServerConfig,
        handler: F,
    ) -> Result<Self, ChatError>
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<Full<Bytes>>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => {
                        break;
                    }

                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            break;
                        };

                        let conn_handler = Arc::clone(&handler);

                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);

                            let service = service_fn(move |req: Request<Incoming>| {
                                let handler = Arc::clone(&conn_handler);

                                async move {
                                    if let Some(rejected) =
                                        reject_untrusted_origin_or_host(req.headers(), port)
                                    {
                                        return Ok::<Response<Full<Bytes>>, Infallible>(rejected);
                                    }

                                    Ok::<Response<Full<Bytes>>, Infallible>(handler(req).await)
                                }
                            });

                            let conn = Http1ServerBuilder::new()
                                .keep_alive(false)
                                .max_buf_size(config.max_header_bytes)
                                .serve_connection(io, service);

                            if let Some(limit) = config.connection_timeout {
                                let _ = timeout(limit, conn).await;
                            } else {
                                let _ = conn.await;
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            port,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            accept_task: Mutex::new(Some(task)),
        })
    }

    pub(crate) fn port(&self) -> u16 {
        self.port
    }

    pub(crate) async fn shutdown(&self) {
        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }

        let accept_task = self.accept_task.lock().take();

        if let Some(task) = accept_task {
            let _ = task.await;
        }
    }
}

pub(crate) fn reject_untrusted_origin_or_host(
    headers: &HeaderMap,
    listening_port: u16,
) -> Option<Response<Full<Bytes>>> {
    if headers.contains_key(ORIGIN) || !is_allowed_host(headers, listening_port) {
        Some(build_json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "Forbidden" }),
        ))
    } else {
        None
    }
}

pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_bearer_header)
}

/// Dispatches a JSON-RPC 2.0 single message or batch array into an HTTP response (`200 OK` with
/// JSON body or `202 Accepted` when every item was a notification).
pub(crate) async fn dispatch_http_json_rpc_body<F, Fut>(
    body_json: Value,
    mut dispatch_item: F,
) -> Response<Full<Bytes>>
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Option<Value>>,
{
    if let Value::Array(batch) = body_json {
        let mut replies = Vec::new();

        for item in batch {
            if let Some(reply) = dispatch_item(item).await {
                replies.push(reply);
            }
        }

        return if replies.is_empty() {
            build_empty_response(StatusCode::ACCEPTED, None)
        } else {
            build_json_response(StatusCode::OK, &Value::Array(replies))
        };
    }

    match dispatch_item(body_json).await {
        Some(reply) => build_json_response(StatusCode::OK, &reply),
        None => build_empty_response(StatusCode::ACCEPTED, None),
    }
}

/// Returns whether `url` targets a loopback HTTP endpoint accepted by local MCP bridges.
pub fn is_loopback_http_url(url: &str) -> bool {
    parse_loopback_http_url(url).is_ok()
}

pub(crate) fn parse_loopback_http_url(raw: &str) -> Result<Url, ChatError> {
    let parsed =
        Url::parse(raw).map_err(|_| ChatError::invalid_request("Invalid MCP endpoint URL"))?;

    if parsed.scheme() != "http" {
        return Err(ChatError::invalid_request(
            "MCP endpoint URL must use http://",
        ));
    }
    if parsed.port().is_none() {
        return Err(ChatError::invalid_request(
            "MCP endpoint URL must specify a port",
        ));
    }

    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();

    if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
        return Err(ChatError::invalid_request(
            "MCP endpoint URL must point to loopback host",
        ));
    }

    Ok(parsed)
}

/// Sends a single JSON-RPC POST request to a loopback MCP HTTP endpoint.
pub async fn post_mcp_loopback_request(
    endpoint_url: &str,
    bearer_token: &str,
    payload: &Value,
) -> Result<Value, ChatError> {
    let parsed_url = parse_loopback_http_url(endpoint_url)?;
    let body = serde_json::to_vec(payload)?;

    let client = HttpClient::builder()
        .no_proxy()
        .timeout(HTTP_IO_TIMEOUT)
        .build()
        .map_err(|err| ChatError::internal(format!("Failed building MCP HTTP client: {err}")))?;

    let mut response = client
        .post(parsed_url)
        .header(AUTHORIZATION, format!("Bearer {bearer_token}"))
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|err| {
            ChatError::internal(format!("Failed connecting to built-in MCP server: {err}"))
        })?;
    let status_code = response.status().as_u16();

    if status_code == 202 || status_code == 204 {
        return Ok(Value::Null);
    }

    let mut body_bytes = Vec::new();
    let max_bytes = MAX_MCP_REQUEST_BODY_BYTES + MAX_HTTP_HEADER_BYTES;

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| ChatError::internal(format!("Failed reading MCP server response: {err}")))?
    {
        if body_bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ChatError::internal("MCP server response exceeded size cap"));
        }
        body_bytes.extend_from_slice(&chunk);
    }

    if !(200..300).contains(&status_code) {
        let message = String::from_utf8_lossy(&body_bytes);
        return Err(ChatError::internal(format!(
            "Built-in MCP server returned HTTP {status_code}: {message}"
        )));
    }

    let parsed: Value = serde_json::from_slice(&body_bytes)?;
    Ok(parsed)
}

/// Validates a JSON-RPC 2.0 request/notification header and extracts its id, method, and params.
pub(crate) fn parse_json_rpc_message(
    raw: &Value,
) -> Result<ParsedJsonRpcMessage<'_>, Option<Value>> {
    let Some(obj) = raw.as_object() else {
        return Err(Some(json_rpc_error(Value::Null, -32600, "Invalid Request")));
    };

    let id = match obj.get("id") {
        Some(Value::String(s)) => Some(Value::String(s.clone())),
        Some(Value::Number(n)) => Some(Value::Number(n.clone())),
        _ => None,
    };

    let jsonrpc = obj.get("jsonrpc").and_then(Value::as_str);
    let method = obj.get("method").and_then(Value::as_str);

    let Some(method_name) = method.filter(|_| jsonrpc == Some("2.0")) else {
        return Err(id.map(|req_id| json_rpc_error(req_id, -32600, "Invalid JSON-RPC 2.0 request")));
    };

    Ok(ParsedJsonRpcMessage {
        id,
        method: method_name,
        params: obj.get("params"),
    })
}

/// Validates HTTP method (`DELETE` -> 204, non-`POST` -> 405), reads a bounded JSON body within
/// `read_timeout`, and parses it as JSON.
pub(crate) async fn read_mcp_post_json(
    req: Request<Incoming>,
    max_body_bytes: usize,
    read_timeout: Duration,
) -> Result<Value, Response<Full<Bytes>>> {
    if req.method() == Method::DELETE {
        return Err(build_empty_response(StatusCode::NO_CONTENT, None));
    }
    if req.method() != Method::POST {
        return Err(build_empty_response(
            StatusCode::METHOD_NOT_ALLOWED,
            Some("POST, DELETE"),
        ));
    }
    if req.body().size_hint().lower() > max_body_bytes as u64 {
        return Err(build_json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json_rpc_error(Value::Null, -32600, "Request body too large"),
        ));
    }

    let body_bytes = match timeout(
        read_timeout,
        Limited::new(req.into_body(), max_body_bytes).collect(),
    )
    .await
    {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) if err.downcast_ref::<LengthLimitError>().is_some() => {
            return Err(build_json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json_rpc_error(Value::Null, -32600, "Request body too large"),
            ));
        }
        Ok(Err(_)) | Err(_) => {
            return Err(build_json_response(
                StatusCode::BAD_REQUEST,
                &json_rpc_error(Value::Null, -32700, "Failed reading request body"),
            ));
        }
    };

    serde_json::from_slice(&body_bytes).map_err(|_| {
        build_json_response(
            StatusCode::BAD_REQUEST,
            &json_rpc_error(Value::Null, -32700, "Invalid JSON"),
        )
    })
}

pub(crate) fn build_json_response(status: StatusCode, payload: &Value) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;

    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );

    response
}

pub(crate) fn build_empty_response(
    status: StatusCode,
    allow: Option<&'static str>,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = status;
    let headers = response.headers_mut();

    if let Some(allow_val) = allow {
        headers.insert(ALLOW, HeaderValue::from_static(allow_val));
    }

    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));

    response
}

pub(crate) fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

pub(crate) fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

pub(crate) fn generate_bearer_token() -> Result<String, ChatError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| ChatError::internal(format!("Failed generating MCP token: {error}")))?;
    Ok(hex::encode(bytes))
}

pub(crate) fn parse_bearer_header(value: &str) -> Option<&str> {
    let (scheme, token) = value.trim().split_once(' ')?;

    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }

    let trimmed = token.trim();

    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut diff = 0u8;

    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }

    diff == 0
}

pub(crate) fn is_allowed_host(headers: &HeaderMap, listening_port: u16) -> bool {
    let Some(host) = headers.get(HOST).and_then(|val| val.to_str().ok()) else {
        return false;
    };

    let lower = host.trim().to_ascii_lowercase();
    let expected_ip = format!("127.0.0.1:{listening_port}");
    let expected_local = format!("localhost:{listening_port}");
    let expected_v6 = format!("[::1]:{listening_port}");

    lower == expected_ip
        || lower == expected_local
        || lower == expected_v6
        || lower == "127.0.0.1"
        || lower == "localhost"
        || lower == "[::1]"
}
