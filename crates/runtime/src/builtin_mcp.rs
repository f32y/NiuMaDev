use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs};

use bytes::Bytes;
use http::header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as HttpBody, Incoming};
use hyper::server::conn::http1::Builder as Http1ServerBuilder;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use nmd_protocol::chat::{
    HTML_RENDER_DEFAULT_HEIGHT, HTML_RENDER_MAX_HEIGHT, HTML_RENDER_MAX_TITLE_LENGTH,
    HTML_RENDER_MIN_HEIGHT, HtmlRenderRef, clamp_html_render_height,
};
use nmd_protocol::id::{ChatId, McpServerId};
use nmd_protocol::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use nmd_storage::html_render_store::HtmlRenderStore;
use parking_lot::Mutex;
use reqwest::Client as HttpClient;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::io::stdio;
use rmcp::{ErrorData as McpError, ServiceExt};
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use url::Url;

use crate::error::RuntimeError;

pub const HTML_RENDER_MCP_SERVER_NAME: &str = "niumadev_ui";
pub const HTML_RENDER_TOOL_NAME: &str = "html_render";
pub const HTML_RENDER_MAX_SOURCE_BYTES: usize = 512 * 1024;
pub const MAX_MCP_REQUEST_BODY_BYTES: usize = 1024 * 1024;
pub const MCP_BRIDGE_URL_ENV: &str = "NMT_MCP_URL";
pub const MCP_BRIDGE_TOKEN_ENV: &str = "NMT_MCP_TOKEN";
pub const MCP_BRIDGE_BIN_ENV: &str = "NMT_MCP_BRIDGE_BIN";
pub const MCP_BRIDGE_BINARY_NAME: &str = "nmd-mcp-bridge";

const MCP_PATH: &str = "/mcp";
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);

const HTML_RENDER_TOOL_DESCRIPTION: &str = "Render a self-contained HTML page (chart, diagram, comparison table, report, interactive widget, or UI mockup) inline in the conversation stream. Pass either inline `html` (preferred, <= 512 KiB) or `path` (absolute `.html` file inside the workspace or temp directory when not in read-only mode). Do not duplicate or restate the full visual in your text reply.";

#[derive(Clone, Debug)]
pub struct BuiltinMcpGrant {
    pub chat_id: ChatId,
    pub workspace_roots: Vec<PathBuf>,
    pub allow_file_read: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinMcpEndpoint {
    pub url: String,
    pub port: u16,
    pub token: String,
}

impl BuiltinMcpEndpoint {
    pub fn to_http_server_config(&self) -> McpServerConfig {
        McpServerConfig {
            id: McpServerId::from(HTML_RENDER_MCP_SERVER_NAME),
            name: HTML_RENDER_MCP_SERVER_NAME.to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            updated_at_ms: 0,
            transport: McpTransportConfig::Http {
                url: self.url.clone(),
                headers: vec![McpKeyValueEntry {
                    name: "Authorization".to_string(),
                    value: format!("Bearer {}", self.token),
                }],
            },
        }
    }

    pub fn to_stdio_bridge_config(&self, bridge_binary: impl Into<String>) -> McpServerConfig {
        McpServerConfig {
            id: McpServerId::from(HTML_RENDER_MCP_SERVER_NAME),
            name: HTML_RENDER_MCP_SERVER_NAME.to_string(),
            scope: McpServerScope::Global,
            workspace_id: None,
            enabled: true,
            updated_at_ms: 0,
            transport: McpTransportConfig::Stdio {
                command: bridge_binary.into(),
                args: vec!["--url".to_string(), self.url.clone()],
                env: vec![McpKeyValueEntry {
                    name: MCP_BRIDGE_TOKEN_ENV.to_string(),
                    value: self.token.clone(),
                }],
            },
        }
    }
}

struct GrantStore {
    grants_by_token: HashMap<String, BuiltinMcpGrant>,
    tokens_by_chat: HashMap<ChatId, HashSet<String>>,
    shared_tokens_by_scope: HashMap<String, String>,
    disposed: bool,
}

impl GrantStore {
    fn new() -> Self {
        Self {
            grants_by_token: HashMap::new(),
            tokens_by_chat: HashMap::new(),
            shared_tokens_by_scope: HashMap::new(),
            disposed: false,
        }
    }

    fn issue(&mut self, grant: BuiltinMcpGrant, token: String) -> Result<(), RuntimeError> {
        if self.disposed {
            return Err(RuntimeError::internal(
                "Built-in MCP server has been shut down",
            ));
        }

        let chat_id = grant.chat_id.clone();

        self.grants_by_token.insert(token.clone(), grant);

        self.tokens_by_chat
            .entry(chat_id)
            .or_default()
            .insert(token);

        Ok(())
    }

    fn issue_shared(
        &mut self,
        scope_key: &str,
        grant: BuiltinMcpGrant,
    ) -> Result<String, RuntimeError> {
        if self.disposed {
            return Err(RuntimeError::internal(
                "Built-in MCP server has been shut down",
            ));
        }

        if let Some(existing) = self.shared_tokens_by_scope.get(scope_key).cloned() {
            self.grants_by_token.insert(existing.clone(), grant);

            return Ok(existing);
        }

        let token = generate_bearer_token()?;

        self.grants_by_token.insert(token.clone(), grant);

        self.shared_tokens_by_scope
            .insert(scope_key.to_string(), token.clone());

        Ok(token)
    }

    fn revoke_chat(&mut self, chat_id: &ChatId) {
        if let Some(tokens) = self.tokens_by_chat.remove(chat_id) {
            for token in tokens {
                self.grants_by_token.remove(&token);
            }
        }
    }

    fn authenticate(&self, bearer_token: &str) -> Option<BuiltinMcpGrant> {
        let mut matched: Option<BuiltinMcpGrant> = None;

        for (stored_token, grant) in &self.grants_by_token {
            if constant_time_eq(stored_token.as_bytes(), bearer_token.as_bytes()) {
                matched = Some(grant.clone());
            }
        }

        matched
    }

    fn dispose(&mut self) {
        self.disposed = true;

        self.grants_by_token.clear();
        self.tokens_by_chat.clear();
        self.shared_tokens_by_scope.clear();
    }
}

/// Loopback-only HTTP MCP server exposing the built-in `html_render` tool with per-chat
/// 256-bit Bearer tokens, Origin/Host checks, and bounded request bodies.
pub struct BuiltinMcpServer {
    port: u16,
    url: String,
    grants: Arc<Mutex<GrantStore>>,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl BuiltinMcpServer {
    pub async fn start(html_renders: Arc<HtmlRenderStore>) -> Result<Arc<Self>, RuntimeError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}{MCP_PATH}");
        let grants = Arc::new(Mutex::new(GrantStore::new()));

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let loop_grants = Arc::clone(&grants);
        let loop_renders = Arc::clone(&html_renders);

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

                        let conn_grants = Arc::clone(&loop_grants);
                        let conn_renders = Arc::clone(&loop_renders);

                        tokio::spawn(async move {
                            let _ = handle_connection(stream, port, conn_grants, conn_renders).await;
                        });
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            port,
            url,
            grants,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            accept_task: Mutex::new(Some(task)),
        }))
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn issue_grant(&self, grant: BuiltinMcpGrant) -> Result<BuiltinMcpEndpoint, RuntimeError> {
        let token = generate_bearer_token()?;

        self.grants.lock().issue(grant, token.clone())?;

        Ok(BuiltinMcpEndpoint {
            url: self.url.clone(),
            port: self.port,
            token,
        })
    }

    /// Reuses a single grant per scope so process-pooled backends can share one MCP server patch
    /// across concurrent chats without revoking sibling tokens when one chat closes.
    pub fn issue_shared_grant(
        &self,
        scope_key: &str,
        grant: BuiltinMcpGrant,
    ) -> Result<BuiltinMcpEndpoint, RuntimeError> {
        let token = self.grants.lock().issue_shared(scope_key, grant)?;

        Ok(BuiltinMcpEndpoint {
            url: self.url.clone(),
            port: self.port,
            token,
        })
    }

    pub fn revoke_chat(&self, chat_id: &ChatId) {
        self.grants.lock().revoke_chat(chat_id);
    }

    pub async fn shutdown(&self) {
        self.grants.lock().dispose();

        if let Some(tx) = self.shutdown_tx.lock().take() {
            let _ = tx.send(());
        }

        let accept_task = self.accept_task.lock().take();

        if let Some(task) = accept_task {
            let _ = task.await;
        }
    }
}

/// Parses `--url <endpoint>` or `--url=<endpoint>` from CLI arguments for the stdio MCP bridge.
pub fn parse_mcp_bridge_url_arg<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        let token = arg.as_ref();

        if token == "--url" {
            return iter
                .next()
                .map(|val| val.as_ref().trim().to_string())
                .filter(|val| !val.is_empty());
        }

        if let Some(inline) = token.strip_prefix("--url=") {
            let trimmed = inline.trim();

            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}

/// Runs the built-in loopback MCP stdio bridge until the client closes stdin.
pub async fn run_mcp_stdio_bridge(
    endpoint_url: String,
    bearer_token: String,
) -> Result<(), RuntimeError> {
    let handler = McpBridgeHandler::new(endpoint_url, bearer_token)?;

    let running = handler.serve(stdio()).await.map_err(|error| {
        RuntimeError::internal(format!("Failed starting MCP stdio bridge: {error}"))
    })?;

    running.waiting().await.map_err(|error| {
        RuntimeError::internal(format!("MCP stdio bridge exited with error: {error}"))
    })?;

    Ok(())
}

/// Returns whether `url` targets a loopback HTTP endpoint accepted by `McpBridgeHandler`.
pub fn is_loopback_http_url(url: &str) -> bool {
    parse_loopback_http_url(url).is_ok()
}

/// Resolves the stdio MCP bridge executable from override env, sibling binary, `PATH`, or the
/// `NiuMaDev` app binary itself (which supports `--url` + `NMT_MCP_TOKEN` bridge mode inline).
pub fn resolve_mcp_bridge_binary(
    current_exe: Option<&Path>,
    env_override: Option<&str>,
    path_env: Option<&str>,
) -> Option<String> {
    if let Some(override_path) = env_override.map(str::trim).filter(|path| !path.is_empty())
        && Path::new(override_path).is_file()
    {
        return Some(override_path.to_string());
    }

    let binary_filename = if cfg!(windows) {
        format!("{MCP_BRIDGE_BINARY_NAME}.exe")
    } else {
        MCP_BRIDGE_BINARY_NAME.to_string()
    };

    if let Some(exe) = current_exe
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(&binary_filename);

        if sibling.is_file() {
            return Some(sibling.to_string_lossy().into_owned());
        }

        // Cargo integration test binaries live in `target/<profile>/deps/`, one level below `target/<profile>/`.
        if dir.file_name().and_then(|name| name.to_str()) == Some("deps")
            && let Some(profile_dir) = dir.parent()
        {
            let parent_sibling = profile_dir.join(&binary_filename);

            if parent_sibling.is_file() {
                return Some(parent_sibling.to_string_lossy().into_owned());
            }
        }
    }

    if let Some(raw_path) = path_env {
        for dir in env::split_paths(raw_path) {
            let candidate = dir.join(&binary_filename);

            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }

    if let Some(exe) = current_exe
        && exe.is_file()
        && exe
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case("niumadev"))
    {
        return Some(exe.to_string_lossy().into_owned());
    }

    None
}

/// Discovers the stdio MCP bridge binary for the running process.
pub fn discover_mcp_bridge_binary() -> Option<String> {
    let current_exe = env::current_exe().ok();
    let env_override = env::var(MCP_BRIDGE_BIN_ENV).ok();
    let path_env = env::var("PATH").ok();

    resolve_mcp_bridge_binary(
        current_exe.as_deref(),
        env_override.as_deref(),
        path_env.as_deref(),
    )
}

/// Official `rmcp` stdio `ServerHandler` used by the `nmd-mcp-bridge` helper binary to expose
/// `BuiltinMcpServer` over stdio to agents that do not support Streamable HTTP MCP directly.
#[derive(Clone, Debug)]
pub struct McpBridgeHandler {
    endpoint_url: String,
    bearer_token: String,
}

impl McpBridgeHandler {
    pub fn new(endpoint_url: String, bearer_token: String) -> Result<Self, RuntimeError> {
        parse_loopback_http_url(&endpoint_url)?;

        if bearer_token.trim().is_empty() {
            return Err(RuntimeError::invalid_request(
                "MCP bridge bearer token cannot be empty",
            ));
        }

        Ok(Self {
            endpoint_url,
            bearer_token,
        })
    }
}

impl ServerHandler for McpBridgeHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(HTML_RENDER_MCP_SERVER_NAME, "1.0.0"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        });

        let response = post_mcp_loopback_request(&self.endpoint_url, &self.bearer_token, &payload)
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        let tools_value = response
            .get("result")
            .and_then(|result| result.get("tools"))
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));

        let tools: Vec<Tool> = serde_json::from_value(tools_value)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": request.name,
                "arguments": request.arguments.unwrap_or_default(),
            }
        });

        let response = post_mcp_loopback_request(&self.endpoint_url, &self.bearer_token, &payload)
            .await
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        if let Some(error_obj) = response.get("error") {
            let message = error_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("MCP server returned an error")
                .to_string();

            return Ok(CallToolResponse::Complete(CallToolResult::error(vec![
                ContentBlock::text(message),
            ])));
        }

        let result_value = response.get("result").cloned().ok_or_else(|| {
            McpError::internal_error("Missing result field from built-in MCP server", None)
        })?;

        let result: CallToolResult = serde_json::from_value(result_value)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;

        Ok(CallToolResponse::Complete(result))
    }
}

pub fn html_render_tool_definition() -> Tool {
    let schema_value = json!({
        "type": "object",
        "properties": {
            "title": {
                "type": "string",
                "minLength": 1,
                "maxLength": HTML_RENDER_MAX_TITLE_LENGTH,
                "description": "Short descriptive title for the rendered visual."
            },
            "html": {
                "type": "string",
                "minLength": 1,
                "maxLength": HTML_RENDER_MAX_SOURCE_BYTES,
                "description": "Complete self-contained HTML document (<= 512 KiB). Preferred over path."
            },
            "path": {
                "type": "string",
                "description": "Absolute path to a local .html file inside the workspace or temp directory."
            },
            "height": {
                "type": "integer",
                "minimum": HTML_RENDER_MIN_HEIGHT,
                "maximum": HTML_RENDER_MAX_HEIGHT,
                "default": HTML_RENDER_DEFAULT_HEIGHT,
                "description": "Initial frame height in CSS pixels."
            }
        },
        "required": ["title"],
        "additionalProperties": false
    });

    let input_schema: JsonObject = match schema_value {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    };

    let mut tool = Tool::new(
        HTML_RENDER_TOOL_NAME,
        HTML_RENDER_TOOL_DESCRIPTION,
        Arc::new(input_schema),
    );

    tool.title = Some("Render HTML".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Render HTML")
            .read_only(true)
            .destructive(false)
            .idempotent(false)
            .open_world(false),
    );

    tool
}

/// Sends a single JSON-RPC POST request to a loopback `BuiltinMcpServer` endpoint.
pub async fn post_mcp_loopback_request(
    endpoint_url: &str,
    bearer_token: &str,
    payload: &Value,
) -> Result<Value, RuntimeError> {
    let parsed_url = parse_loopback_http_url(endpoint_url)?;
    let body = serde_json::to_vec(payload)?;

    let client = HttpClient::builder()
        .no_proxy()
        .timeout(HTTP_IO_TIMEOUT)
        .build()
        .map_err(|err| RuntimeError::internal(format!("Failed building MCP HTTP client: {err}")))?;

    let mut response = client
        .post(parsed_url)
        .header(AUTHORIZATION, format!("Bearer {bearer_token}"))
        .header(CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|err| {
            RuntimeError::internal(format!("Failed connecting to built-in MCP server: {err}"))
        })?;

    let status_code = response.status().as_u16();

    if status_code == 202 || status_code == 204 {
        return Ok(Value::Null);
    }

    let mut body_bytes = Vec::new();

    let max_bytes = MAX_MCP_REQUEST_BODY_BYTES + MAX_HTTP_HEADER_BYTES;

    while let Some(chunk) = response.chunk().await.map_err(|err| {
        RuntimeError::internal(format!("Failed reading MCP server response: {err}"))
    })? {
        if body_bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(RuntimeError::internal(
                "MCP server response exceeded size cap",
            ));
        }

        body_bytes.extend_from_slice(&chunk);
    }

    if !(200..300).contains(&status_code) {
        let message = String::from_utf8_lossy(&body_bytes);

        return Err(RuntimeError::internal(format!(
            "Built-in MCP server returned HTTP {status_code}: {message}"
        )));
    }

    let parsed: Value = serde_json::from_slice(&body_bytes)?;

    Ok(parsed)
}

async fn handle_connection(
    stream: TcpStream,
    listening_port: u16,
    grants: Arc<Mutex<GrantStore>>,
    html_renders: Arc<HtmlRenderStore>,
) -> Result<(), RuntimeError> {
    let io = TokioIo::new(stream);

    let service = service_fn(move |req: Request<Incoming>| {
        let grants = Arc::clone(&grants);
        let html_renders = Arc::clone(&html_renders);

        async move {
            Ok::<Response<Full<Bytes>>, Infallible>(
                handle_http_request(req, listening_port, grants, html_renders).await,
            )
        }
    });

    let _ = timeout(
        HTTP_IO_TIMEOUT,
        Http1ServerBuilder::new()
            .keep_alive(false)
            .max_buf_size(MAX_HTTP_HEADER_BYTES)
            .serve_connection(io, service),
    )
    .await;

    Ok(())
}

async fn handle_http_request(
    req: Request<Incoming>,
    listening_port: u16,
    grants: Arc<Mutex<GrantStore>>,
    html_renders: Arc<HtmlRenderStore>,
) -> Response<Full<Bytes>> {
    if req.headers().contains_key(ORIGIN) || !is_allowed_host(req.headers(), listening_port) {
        return build_json_response(StatusCode::FORBIDDEN, &json!({ "error": "Forbidden" }));
    }

    if req.uri().path() != MCP_PATH {
        return build_json_response(StatusCode::NOT_FOUND, &json!({ "error": "Not found" }));
    }

    let grant = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_bearer_header)
        .and_then(|token| grants.lock().authenticate(token));

    let Some(grant) = grant else {
        return build_json_response(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "Unauthorized" }),
        );
    };

    if req.method() == Method::DELETE {
        return build_empty_response(StatusCode::NO_CONTENT, None);
    }

    if req.method() != Method::POST {
        return build_empty_response(StatusCode::METHOD_NOT_ALLOWED, Some("POST, DELETE"));
    }

    if req.body().size_hint().lower() > MAX_MCP_REQUEST_BODY_BYTES as u64 {
        return build_json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json_rpc_error(Value::Null, -32600, "Request body too large"),
        );
    }

    let body_bytes = match timeout(
        HTTP_IO_TIMEOUT,
        Limited::new(req.into_body(), MAX_MCP_REQUEST_BODY_BYTES).collect(),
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

        for item in batch {
            if let Some(reply) = dispatch_json_rpc(&item, &grant, &html_renders) {
                replies.push(reply);
            }
        }

        return if replies.is_empty() {
            build_empty_response(StatusCode::ACCEPTED, None)
        } else {
            build_json_response(StatusCode::OK, &Value::Array(replies))
        };
    }

    match dispatch_json_rpc(&body_json, &grant, &html_renders) {
        Some(reply) => build_json_response(StatusCode::OK, &reply),
        None => build_empty_response(StatusCode::ACCEPTED, None),
    }
}

fn dispatch_json_rpc(
    raw: &Value,
    grant: &BuiltinMcpGrant,
    html_renders: &HtmlRenderStore,
) -> Option<Value> {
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

    let req_id = id?;
    let method_name = method.unwrap_or_default();
    let params = obj.get("params");

    match method_name {
        "initialize" => {
            let version = params
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_MCP_PROTOCOL_VERSION);

            Some(json_rpc_result(
                req_id,
                json!({
                    "protocolVersion": version,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": HTML_RENDER_MCP_SERVER_NAME,
                        "version": "1.0.0"
                    }
                }),
            ))
        }
        "ping" => Some(json_rpc_result(req_id, json!({}))),
        "tools/list" => {
            let tool = html_render_tool_definition();

            Some(json_rpc_result(req_id, json!({ "tools": [tool] })))
        }
        "tools/call" => Some(handle_tools_call(req_id, params, grant, html_renders)),
        other => Some(json_rpc_error(
            req_id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

fn handle_tools_call(
    req_id: Value,
    params: Option<&Value>,
    grant: &BuiltinMcpGrant,
    html_renders: &HtmlRenderStore,
) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return json_rpc_error(req_id, -32602, "Invalid tools/call parameters");
    };

    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return json_rpc_error(req_id, -32602, "Invalid tools/call parameters");
    };

    if tool_name != HTML_RENDER_TOOL_NAME {
        let error_result = CallToolResult::error(vec![ContentBlock::text(format!(
            "Unknown tool: {tool_name}"
        ))]);

        return json_rpc_result(
            req_id,
            serde_json::to_value(error_result).unwrap_or(Value::Null),
        );
    }

    let args = params_obj
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);

    match execute_html_render(&args, grant, html_renders) {
        Ok(render_ref) => {
            let summary = json!({
                "htmlRender": render_ref,
                "message": "Rendered inline in the conversation stream. Do not repeat or restate what the visual already shows."
            });

            let result = CallToolResult::structured(summary);

            json_rpc_result(req_id, serde_json::to_value(result).unwrap_or(Value::Null))
        }
        Err(message) => {
            let result = CallToolResult::error(vec![ContentBlock::text(message)]);

            json_rpc_result(req_id, serde_json::to_value(result).unwrap_or(Value::Null))
        }
    }
}

fn execute_html_render(
    args: &Map<String, Value>,
    grant: &BuiltinMcpGrant,
    html_renders: &HtmlRenderStore,
) -> Result<HtmlRenderRef, String> {
    let raw_title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    if raw_title.is_empty() {
        return Err("`title` must be a non-empty string.".to_string());
    }

    let title: String = raw_title
        .chars()
        .take(HTML_RENDER_MAX_TITLE_LENGTH)
        .collect();

    let height = args
        .get("height")
        .and_then(Value::as_f64)
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| clamp_html_render_height(val.round() as u32))
        .unwrap_or(HTML_RENDER_DEFAULT_HEIGHT);

    let inline_html = args.get("html").and_then(Value::as_str);
    let file_path = args.get("path").and_then(Value::as_str);

    let html_source = match (inline_html, file_path) {
        (Some(_), Some(_)) => {
            return Err("Provide either `html` or `path`, not both.".to_string());
        }
        (None, None) => {
            return Err("Provide either inline `html` or a `.html` file `path`.".to_string());
        }
        (Some(raw_html), None) => {
            if raw_html.trim().is_empty() {
                return Err("`html` cannot be empty.".to_string());
            }

            if raw_html.len() > HTML_RENDER_MAX_SOURCE_BYTES {
                return Err(format!(
                    "`html` exceeds the {} KiB size limit.",
                    HTML_RENDER_MAX_SOURCE_BYTES / 1024
                ));
            }

            raw_html.to_string()
        }
        (None, Some(raw_path)) => read_allowed_html_file(raw_path, grant)?,
    };

    let put_result = html_renders
        .put(&html_source)
        .map_err(|error| error.to_string())?;

    Ok(HtmlRenderRef {
        render_id: put_result.render_id,
        title,
        height,
        byte_length: put_result.byte_length,
    })
}

fn read_allowed_html_file(raw_path: &str, grant: &BuiltinMcpGrant) -> Result<String, String> {
    if !grant.allow_file_read {
        return Err("Reading local HTML files is disabled in read-only mode.".to_string());
    }

    let candidate = Path::new(raw_path);

    if !candidate.is_absolute() {
        return Err("`path` must be an absolute path to a `.html` file.".to_string());
    }

    let extension = candidate
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);

    if !matches!(extension.as_deref(), Some("html" | "htm")) {
        return Err("`path` must reference a `.html` or `.htm` file.".to_string());
    }

    let canonical = fs::canonicalize(candidate)
        .map_err(|_| "HTML file path could not be resolved.".to_string())?;

    let mut allowed_roots: Vec<PathBuf> = grant
        .workspace_roots
        .iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .collect();

    if let Ok(temp_root) = fs::canonicalize(env::temp_dir()) {
        allowed_roots.push(temp_root);
    }

    let within_allowed = allowed_roots.iter().any(|root| canonical.starts_with(root));

    if !within_allowed {
        return Err(
            "HTML file path must reside inside an active workspace or temp directory.".to_string(),
        );
    }

    let metadata =
        fs::metadata(&canonical).map_err(|_| "Unable to read HTML file metadata.".to_string())?;

    if !metadata.is_file() {
        return Err("`path` must refer to a regular file.".to_string());
    }

    if metadata.len() as usize > HTML_RENDER_MAX_SOURCE_BYTES {
        return Err(format!(
            "HTML file exceeds the {} KiB size limit.",
            HTML_RENDER_MAX_SOURCE_BYTES / 1024
        ));
    }

    fs::read_to_string(&canonical).map_err(|error| format!("Failed to read HTML file: {error}"))
}

fn build_json_response(status: StatusCode, payload: &Value) -> Response<Full<Bytes>> {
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

fn build_empty_response(status: StatusCode, allow: Option<&'static str>) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));

    *response.status_mut() = status;

    let headers = response.headers_mut();

    if let Some(allow_val) = allow {
        headers.insert(ALLOW, HeaderValue::from_static(allow_val));
    }

    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));

    response
}

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn json_rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn generate_bearer_token() -> Result<String, RuntimeError> {
    let mut bytes = [0u8; 32];

    getrandom::fill(&mut bytes)
        .map_err(|error| RuntimeError::internal(format!("Failed generating MCP token: {error}")))?;

    Ok(hex::encode(bytes))
}

fn parse_bearer_header(value: &str) -> Option<&str> {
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

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut diff = 0u8;

    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }

    diff == 0
}

fn is_allowed_host(headers: &HeaderMap, listening_port: u16) -> bool {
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

fn parse_loopback_http_url(raw: &str) -> Result<Url, RuntimeError> {
    let parsed =
        Url::parse(raw).map_err(|_| RuntimeError::invalid_request("Invalid MCP endpoint URL"))?;

    if parsed.scheme() != "http" {
        return Err(RuntimeError::invalid_request(
            "MCP endpoint URL must use http://",
        ));
    }

    if parsed.port().is_none() {
        return Err(RuntimeError::invalid_request(
            "MCP endpoint URL must specify a port",
        ));
    }

    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();

    if host != "127.0.0.1" && host != "localhost" && host != "[::1]" {
        return Err(RuntimeError::invalid_request(
            "MCP endpoint URL must point to loopback host",
        ));
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn parse_mcp_bridge_url_arg_handles_split_and_inline_forms() {
        assert_eq!(
            parse_mcp_bridge_url_arg(["--url", "http://127.0.0.1:4000/mcp"]),
            Some("http://127.0.0.1:4000/mcp".to_string())
        );
        assert_eq!(
            parse_mcp_bridge_url_arg(["--other", "--url=http://localhost:5100/mcp"]),
            Some("http://localhost:5100/mcp".to_string())
        );
        assert_eq!(parse_mcp_bridge_url_arg(["--url", "   "]), None);
        assert_eq!(parse_mcp_bridge_url_arg(["--flag"]), None);
    }

    #[test]
    fn resolve_mcp_bridge_binary_prefers_override_then_sibling_then_app_fallback() {
        let dir = TempDir::new().expect("temp dir");

        let app_name = if cfg!(windows) {
            "NiuMaDev.exe"
        } else {
            "NiuMaDev"
        };

        let bridge_name = if cfg!(windows) {
            "nmd-mcp-bridge.exe"
        } else {
            "nmd-mcp-bridge"
        };

        let app_exe = dir.path().join(app_name);
        let override_exe = dir.path().join("custom-bridge.exe");

        fs::write(&app_exe, b"").expect("write fake app");
        fs::write(&override_exe, b"").expect("write fake override");

        // Without sibling or override, NiuMaDev executable serves the stdio bridge itself.
        let fallback = resolve_mcp_bridge_binary(Some(&app_exe), None, None);

        assert_eq!(fallback, Some(app_exe.to_string_lossy().into_owned()));

        // Non-NiuMaDev executables (such as cargo test runners) must not self-fallback.
        let test_exe = dir.path().join("nmd_app-deadbeef.exe");

        fs::write(&test_exe, b"").expect("write fake test runner");

        assert_eq!(resolve_mcp_bridge_binary(Some(&test_exe), None, None), None);

        // Once sibling nmd-mcp-bridge exists, it takes priority over the app binary fallback.
        let sibling_bridge = dir.path().join(bridge_name);

        fs::write(&sibling_bridge, b"").expect("write fake sibling bridge");

        assert_eq!(
            resolve_mcp_bridge_binary(Some(&app_exe), None, None),
            Some(sibling_bridge.to_string_lossy().into_owned())
        );

        // Explicit NMT_MCP_BRIDGE_BIN override wins over sibling binary.
        assert_eq!(
            resolve_mcp_bridge_binary(Some(&app_exe), Some(&override_exe.to_string_lossy()), None),
            Some(override_exe.to_string_lossy().into_owned())
        );

        assert!(is_loopback_http_url("http://127.0.0.1:4321/mcp"));
        assert!(!is_loopback_http_url("https://mcp.example.com/mcp"));
    }
}
