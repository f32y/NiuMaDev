use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{AUTHORIZATION, ORIGIN};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as HttpBody, Incoming};
use hyper::server::conn::http1::Builder as Http1ServerBuilder;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use uuid::Uuid;

use super::stdio_proxy::StdioMcpUpstream;
use crate::builtin_mcp::{
    build_empty_response, build_json_response, constant_time_eq, is_allowed_host, json_rpc_error,
    parse_bearer_header,
};
use crate::error::ChatError;

const MCP_ROUTE_PREFIX: &str = "/mcp/";
const MAX_HTTP_HEADER_BYTES: usize = 32 * 1024;
const MAX_SHARED_MCP_BODY_BYTES: usize = 16 * 1024 * 1024;
const HTTP_BODY_READ_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct RegisteredRoute {
    bearer_token: String,
    session_id: String,
    upstream: Arc<StdioMcpUpstream>,
}

/// Single loopback Streamable HTTP server multiplexing all Stdio MCP servers configured with
/// `share_via_http = true` under `/mcp/<route_id>` paths on one auto-assigned `127.0.0.1` port.
pub(crate) struct SharedMcpHttpGateway {
    port: u16,
    routes: Arc<RwLock<HashMap<String, RegisteredRoute>>>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl SharedMcpHttpGateway {
    pub(crate) async fn start() -> Result<Arc<Self>, ChatError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();

        let routes: Arc<RwLock<HashMap<String, RegisteredRoute>>> =
            Arc::new(RwLock::new(HashMap::new()));

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let loop_routes = Arc::clone(&routes);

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

                        let conn_routes = Arc::clone(&loop_routes);

                        tokio::spawn(async move {
                            let _ = handle_connection(stream, port, conn_routes).await;
                        });
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            port,
            routes,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            accept_task: Mutex::new(Some(task)),
        }))
    }

    pub(crate) fn register_route(
        &self,
        route_id: String,
        bearer_token: String,
        upstream: Arc<StdioMcpUpstream>,
    ) -> String {
        let session_id = Uuid::new_v4().to_string();
        let url = format!("http://127.0.0.1:{}{MCP_ROUTE_PREFIX}{route_id}", self.port);

        self.routes.write().insert(
            route_id,
            RegisteredRoute {
                bearer_token,
                session_id,
                upstream,
            },
        );

        url
    }

    pub(crate) fn unregister_route(&self, route_id: &str) {
        self.routes.write().remove(route_id);
    }

    pub(crate) async fn shutdown(&self) {
        self.routes.write().clear();

        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }

        let accept_task = self.accept_task.lock().take();

        if let Some(task) = accept_task {
            let _ = task.await;
        }
    }
}

async fn handle_connection(
    stream: TcpStream,
    listening_port: u16,
    routes: Arc<RwLock<HashMap<String, RegisteredRoute>>>,
) -> Result<(), ChatError> {
    let io = TokioIo::new(stream);

    let service = service_fn(move |req: Request<Incoming>| {
        let routes = Arc::clone(&routes);

        async move {
            Ok::<Response<Full<Bytes>>, Infallible>(
                handle_http_request(req, listening_port, routes).await,
            )
        }
    });

    // Do not wrap `serve_connection` in a short timeout: downstream `tools/call` requests on
    // external MCP servers may legitimately run for several minutes.
    let _ = Http1ServerBuilder::new()
        .keep_alive(false)
        .max_buf_size(MAX_HTTP_HEADER_BYTES)
        .serve_connection(io, service)
        .await;

    Ok(())
}

async fn handle_http_request(
    req: Request<Incoming>,
    listening_port: u16,
    routes: Arc<RwLock<HashMap<String, RegisteredRoute>>>,
) -> Response<Full<Bytes>> {
    if req.headers().contains_key(ORIGIN) || !is_allowed_host(req.headers(), listening_port) {
        return build_json_response(StatusCode::FORBIDDEN, &json!({ "error": "Forbidden" }));
    }

    let Some(route_id) = req
        .uri()
        .path()
        .strip_prefix(MCP_ROUTE_PREFIX)
        .filter(|id| !id.is_empty() && !id.contains('/'))
    else {
        return build_json_response(StatusCode::NOT_FOUND, &json!({ "error": "Not found" }));
    };

    let route = { routes.read().get(route_id).cloned() };

    let Some(route) = route else {
        return build_json_response(StatusCode::NOT_FOUND, &json!({ "error": "Not found" }));
    };

    let authed = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_bearer_header)
        .is_some_and(|token| constant_time_eq(route.bearer_token.as_bytes(), token.as_bytes()));

    if !authed {
        return build_json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Unauthorized" }),
        );
    }

    if req.method() == Method::DELETE {
        return build_empty_response(StatusCode::NO_CONTENT, None);
    }

    if req.method() != Method::POST {
        return build_empty_response(StatusCode::METHOD_NOT_ALLOWED, Some("POST, DELETE"));
    }

    if req.body().size_hint().lower() > MAX_SHARED_MCP_BODY_BYTES as u64 {
        return build_json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json_rpc_error(Value::Null, -32600, "Request body too large"),
        );
    }

    let body_bytes = match timeout(
        HTTP_BODY_READ_TIMEOUT,
        Limited::new(req.into_body(), MAX_SHARED_MCP_BODY_BYTES).collect(),
    )
    .await
    {
        Ok(Ok(collected)) => collected.to_bytes(),
        Ok(Err(err)) if err.downcast_ref::<LengthLimitError>().is_some() => {
            return build_json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                &json_rpc_error(Value::Null, -32600, "Request body too large"),
            );
        }
        Ok(Err(_)) | Err(_) => {
            return build_json_response(
                StatusCode::BAD_REQUEST,
                &json_rpc_error(Value::Null, -32700, "Failed reading request body"),
            );
        }
    };

    let body_json: Value = match serde_json::from_slice(&body_bytes) {
        Ok(val) => val,
        Err(_) => {
            return build_json_response(
                StatusCode::BAD_REQUEST,
                &json_rpc_error(Value::Null, -32700, "Invalid JSON"),
            );
        }
    };

    if let Value::Array(batch) = body_json {
        let mut replies = Vec::new();
        let mut saw_initialize = false;

        for item in &batch {
            if is_initialize_request(item) {
                saw_initialize = true;
            }

            if let Some(reply) = route.upstream.handle_json_rpc(item).await {
                replies.push(reply);
            }
        }

        let mut response = if replies.is_empty() {
            build_empty_response(StatusCode::ACCEPTED, None)
        } else {
            build_json_response(StatusCode::OK, &Value::Array(replies))
        };

        if saw_initialize {
            attach_session_header(&mut response, &route.session_id);
        }

        return response;
    }

    let is_init = is_initialize_request(&body_json);

    match route.upstream.handle_json_rpc(&body_json).await {
        Some(reply) => {
            let mut response = build_json_response(StatusCode::OK, &reply);

            if is_init {
                attach_session_header(&mut response, &route.session_id);
            }

            response
        }
        None => build_empty_response(StatusCode::ACCEPTED, None),
    }
}

fn is_initialize_request(raw: &Value) -> bool {
    raw.as_object()
        .and_then(|obj| obj.get("method"))
        .and_then(Value::as_str)
        == Some("initialize")
}

fn attach_session_header(response: &mut Response<Full<Bytes>>, session_id: &str) {
    if let Ok(val) = HeaderValue::from_str(session_id) {
        response.headers_mut().insert("mcp-session-id", val);
    }
}
