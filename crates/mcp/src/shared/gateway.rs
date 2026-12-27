use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderValue, Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use nmd_agent_core::error::ChatError;
use parking_lot::RwLock;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::http_rpc::{
    LoopbackMcpHttpServer, LoopbackServerConfig, build_json_response, constant_time_eq,
    dispatch_http_json_rpc_body, extract_bearer_token, read_mcp_post_json,
};
use crate::shared::stdio_proxy::StdioMcpUpstream;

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
    server: LoopbackMcpHttpServer,
    routes: Arc<RwLock<HashMap<String, RegisteredRoute>>>,
}

impl SharedMcpHttpGateway {
    pub(crate) async fn start() -> Result<Arc<Self>, ChatError> {
        let routes: Arc<RwLock<HashMap<String, RegisteredRoute>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let loop_routes = Arc::clone(&routes);

        // External `tools/call` requests can legitimately run for several minutes, so keep
        // connection lifetime unbounded while still bounding request body reads.
        let server = LoopbackMcpHttpServer::start(
            LoopbackServerConfig {
                max_header_bytes: MAX_HTTP_HEADER_BYTES,
                connection_timeout: None,
            },
            move |req| handle_http_request(req, Arc::clone(&loop_routes)),
        )
        .await?;

        Ok(Arc::new(Self { server, routes }))
    }

    pub(crate) fn register_route(
        &self,
        route_id: String,
        bearer_token: String,
        upstream: Arc<StdioMcpUpstream>,
    ) -> String {
        let session_id = Uuid::new_v4().to_string();
        let url = format!(
            "http://127.0.0.1:{}{MCP_ROUTE_PREFIX}{route_id}",
            self.server.port()
        );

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
        self.server.shutdown().await;
    }
}

async fn handle_http_request(
    req: Request<Incoming>,
    routes: Arc<RwLock<HashMap<String, RegisteredRoute>>>,
) -> Response<Full<Bytes>> {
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

    let authed = extract_bearer_token(req.headers())
        .is_some_and(|token| constant_time_eq(route.bearer_token.as_bytes(), token.as_bytes()));

    if !authed {
        return build_json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Unauthorized" }),
        );
    }

    let body_json =
        match read_mcp_post_json(req, MAX_SHARED_MCP_BODY_BYTES, HTTP_BODY_READ_TIMEOUT).await {
            Ok(val) => val,
            Err(response) => return response,
        };

    let is_batch = matches!(body_json, Value::Array(_));

    let saw_initialize = match &body_json {
        Value::Array(batch) => batch.iter().any(is_initialize_request),
        single => is_initialize_request(single),
    };

    let mut response = dispatch_http_json_rpc_body(body_json, |item| {
        let upstream = Arc::clone(&route.upstream);
        async move { upstream.handle_json_rpc(&item).await }
    })
    .await;

    if saw_initialize && (is_batch || response.status() == StatusCode::OK) {
        attach_session_header(&mut response, &route.session_id);
    }

    response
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
