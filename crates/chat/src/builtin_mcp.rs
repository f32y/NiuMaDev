use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use bytes::Bytes;
use http::header::{ALLOW, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::{Body as HttpBody, Incoming};
use hyper::server::conn::http1::Builder as Http1ServerBuilder;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use nmd_base::id::{ChatId, HtmlRenderId, McpServerId};
use nmd_base::path::{
    is_network_or_device_path, is_windows_drive_path, starts_with_ignore_ascii_case,
    strip_ascii_prefix,
};
use nmd_protocol::chat::{
    HTML_RENDER_DEFAULT_HEIGHT, HTML_RENDER_MAX_HEIGHT, HTML_RENDER_MAX_TITLE_LENGTH,
    HTML_RENDER_MIN_HEIGHT, HTML_RENDER_TOOL_DESCRIPTION, HtmlRenderRef, clamp_html_render_height,
    find_viewport_height_unit, inject_html_render_bootstrap,
};
use nmd_storage::blob_store::{MAX_IMAGE_BLOB_BYTES, sniff_image_media_type};
use nmd_storage::html_render_store::{HTML_RENDER_MAX_ASSEMBLED_BYTES, HtmlRenderStore};
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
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
use tokio::task::{JoinHandle, spawn_blocking};
use tokio::time::timeout;
use url::Url;

use crate::error::ChatError;

pub const HTML_RENDER_MCP_SERVER_NAME: &str = "niumadev_ui";
pub const HTML_RENDER_TOOL_NAME: &str = "html_render";
pub const HTML_RENDER_MAX_SOURCE_BYTES: usize = 512 * 1024;
pub const MAX_MCP_REQUEST_BODY_BYTES: usize = 1024 * 1024;
pub const MCP_BRIDGE_URL_ENV: &str = "NMD_MCP_URL";
pub const MCP_BRIDGE_TOKEN_ENV: &str = "NMD_MCP_TOKEN";
pub const MCP_BRIDGE_BIN_ENV: &str = "NMD_MCP_BRIDGE_BIN";
pub const MCP_BRIDGE_BINARY_NAME: &str = "nmd-mcp-bridge";

const MCP_PATH: &str = "/mcp";
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RENDERS_PER_SESSION: usize = 100;
const MAX_LOCAL_IMAGES_PER_PAGE: usize = 32;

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
                launch: None,
            },
        }
    }
}

struct GrantStore {
    grants_by_token: HashMap<String, BuiltinMcpGrant>,
    tokens_by_chat: HashMap<ChatId, HashSet<String>>,
    shared_tokens_by_scope: HashMap<String, String>,
    renders_by_chat: HashMap<ChatId, HashSet<HtmlRenderId>>,
    disposed: bool,
}

impl GrantStore {
    fn new() -> Self {
        Self {
            grants_by_token: HashMap::new(),
            tokens_by_chat: HashMap::new(),
            shared_tokens_by_scope: HashMap::new(),
            renders_by_chat: HashMap::new(),
            disposed: false,
        }
    }

    fn issue(&mut self, grant: BuiltinMcpGrant, token: String) -> Result<(), ChatError> {
        if self.disposed {
            return Err(ChatError::internal(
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
    ) -> Result<String, ChatError> {
        if self.disposed {
            return Err(ChatError::internal(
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

        self.renders_by_chat.remove(chat_id);
    }

    fn is_render_quota_reached(&self, chat_id: &ChatId) -> bool {
        self.renders_by_chat
            .get(chat_id)
            .is_some_and(|renders| renders.len() >= MAX_RENDERS_PER_SESSION)
    }

    fn record_render(&mut self, chat_id: &ChatId, render_id: HtmlRenderId) {
        self.renders_by_chat
            .entry(chat_id.clone())
            .or_default()
            .insert(render_id);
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
        self.renders_by_chat.clear();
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
    pub async fn start(html_renders: Arc<HtmlRenderStore>) -> Result<Arc<Self>, ChatError> {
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

    pub fn issue_grant(&self, grant: BuiltinMcpGrant) -> Result<BuiltinMcpEndpoint, ChatError> {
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
    ) -> Result<BuiltinMcpEndpoint, ChatError> {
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
) -> Result<(), ChatError> {
    let handler = McpBridgeHandler::new(endpoint_url, bearer_token)?;

    let running = handler.serve(stdio()).await.map_err(|error| {
        ChatError::internal(format!("Failed starting MCP stdio bridge: {error}"))
    })?;

    running.waiting().await.map_err(|error| {
        ChatError::internal(format!("MCP stdio bridge exited with error: {error}"))
    })?;

    Ok(())
}

/// Returns whether `url` targets a loopback HTTP endpoint accepted by `McpBridgeHandler`.
pub fn is_loopback_http_url(url: &str) -> bool {
    parse_loopback_http_url(url).is_ok()
}

/// Resolves the stdio MCP bridge executable from override env, sibling binary, `PATH`, or the
/// `NiuMaDev` app binary itself (which supports `--url` + `NMD_MCP_TOKEN` bridge mode inline).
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
    pub fn new(endpoint_url: String, bearer_token: String) -> Result<Self, ChatError> {
        parse_loopback_http_url(&endpoint_url)?;

        if bearer_token.trim().is_empty() {
            return Err(ChatError::invalid_request(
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

async fn handle_connection(
    stream: TcpStream,
    listening_port: u16,
    grants: Arc<Mutex<GrantStore>>,
    html_renders: Arc<HtmlRenderStore>,
) -> Result<(), ChatError> {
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

    let body_json = match read_mcp_post_json(req, MAX_MCP_REQUEST_BODY_BYTES, HTTP_IO_TIMEOUT).await
    {
        Ok(val) => val,
        Err(response) => return response,
    };

    if let Value::Array(batch) = body_json {
        let mut replies = Vec::new();

        for item in batch {
            if let Some(reply) = dispatch_json_rpc(&item, &grant, &grants, &html_renders).await {
                replies.push(reply);
            }
        }

        return if replies.is_empty() {
            build_empty_response(StatusCode::ACCEPTED, None)
        } else {
            build_json_response(StatusCode::OK, &Value::Array(replies))
        };
    }

    match dispatch_json_rpc(&body_json, &grant, &grants, &html_renders).await {
        Some(reply) => build_json_response(StatusCode::OK, &reply),
        None => build_empty_response(StatusCode::ACCEPTED, None),
    }
}

async fn dispatch_json_rpc(
    raw: &Value,
    grant: &BuiltinMcpGrant,
    grants: &Arc<Mutex<GrantStore>>,
    html_renders: &Arc<HtmlRenderStore>,
) -> Option<Value> {
    let message = match parse_json_rpc_message(raw) {
        Ok(message) => message,
        Err(reply) => return reply,
    };

    let req_id = message.id?;
    let method_name = message.method;
    let params = message.params;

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
        "tools/call" => Some(handle_tools_call(req_id, params, grant, grants, html_renders).await),
        other => Some(json_rpc_error(
            req_id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

async fn handle_tools_call(
    req_id: Value,
    params: Option<&Value>,
    grant: &BuiltinMcpGrant,
    grants: &Arc<Mutex<GrantStore>>,
    html_renders: &Arc<HtmlRenderStore>,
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

    if grants.lock().is_render_quota_reached(&grant.chat_id) {
        let result = CallToolResult::error(vec![ContentBlock::text(format!(
            "Session HTML render limit ({MAX_RENDERS_PER_SESSION}) reached."
        ))]);

        return json_rpc_result(req_id, serde_json::to_value(result).unwrap_or(Value::Null));
    }

    let blocking_grant = grant.clone();
    let blocking_store = Arc::clone(html_renders);

    // Offload synchronous filesystem canonicalization, local image reads, Base64 inlining, and
    // atomic disk writes so Tokio's async HTTP workers never block.
    let render_result =
        spawn_blocking(move || execute_html_render(&args, &blocking_grant, &blocking_store))
            .await
            .unwrap_or_else(|_| Err("HTML render worker task failed.".to_string()));

    match render_result {
        Ok(render_ref) => {
            grants
                .lock()
                .record_render(&grant.chat_id, render_ref.render_id.clone());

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
    let extra_roots = [env::temp_dir()];

    execute_html_render_with_extra_roots(args, grant, html_renders, &extra_roots)
}

fn execute_html_render_with_extra_roots(
    args: &Map<String, Value>,
    grant: &BuiltinMcpGrant,
    html_renders: &HtmlRenderStore,
    extra_roots: &[PathBuf],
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

    let allowed_roots = resolve_canonical_roots(&grant.workspace_roots, extra_roots);

    let html_source = match (inline_html, file_path) {
        (Some(_), Some(_)) => {
            return Err("Provide either `html` or `path`, not both.".to_string());
        }
        (None, None) => {
            return Err("Provide either inline `html` or a `.html` file `path`.".to_string());
        }
        (Some(raw_html), None) => {
            if raw_html.trim().is_empty() || raw_html.contains('\0') {
                return Err(
                    "HTML input must be non-empty UTF-8 text without NUL bytes.".to_string()
                );
            }

            if raw_html.len() > HTML_RENDER_MAX_SOURCE_BYTES {
                return Err(format!(
                    "`html` exceeds the {} KiB size limit.",
                    HTML_RENDER_MAX_SOURCE_BYTES / 1024
                ));
            }

            raw_html.to_string()
        }
        (None, Some(raw_path)) => read_allowed_html_file(raw_path, grant, &allowed_roots)?,
    };

    if let Some(forbidden_unit) = find_viewport_height_unit(&html_source) {
        return Err(format!(
            "Viewport height unit \"{forbidden_unit}\" is not allowed because the inline frame auto-sizes to its content. Use content height or fixed pixel heights instead."
        ));
    }

    // Inject bootstrap before inlining local images so `<head>` scanning skips large base64 data.
    let bootstrapped = inject_html_render_bootstrap(&html_source);
    let assembled = inline_local_raster_images(&bootstrapped, &allowed_roots)?;

    let put_result = html_renders
        .put(&assembled)
        .map_err(|error| error.to_string())?;

    Ok(HtmlRenderRef {
        render_id: put_result.render_id,
        title,
        height,
        byte_length: put_result.byte_length,
    })
}

fn resolve_canonical_roots(workspace_roots: &[PathBuf], extra_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut canonical = Vec::with_capacity(workspace_roots.len() + extra_roots.len());
    let mut seen: HashSet<String> = HashSet::new();

    for root in workspace_roots.iter().chain(extra_roots.iter()) {
        let raw = root.to_string_lossy();

        if raw.trim().is_empty() || is_network_or_device_path(raw.as_ref()) {
            continue;
        }

        if let Ok(resolved) = fs::canonicalize(root) {
            let key = if cfg!(windows) {
                resolved.to_string_lossy().to_lowercase()
            } else {
                resolved.to_string_lossy().into_owned()
            };

            if seen.insert(key) {
                canonical.push(resolved);
            }
        }
    }

    canonical
}

fn open_contained_regular_file(
    raw_path: &str,
    allowed_roots: &[PathBuf],
    max_bytes: usize,
    not_allowed_msg: &str,
) -> Result<(Vec<u8>, PathBuf), String> {
    let trimmed = raw_path.trim();

    if trimmed.is_empty() || is_network_or_device_path(trimmed) {
        return Err(not_allowed_msg.to_string());
    }

    let candidate = Path::new(trimmed);

    if !candidate.is_absolute() {
        return Err(not_allowed_msg.to_string());
    }

    let initial_meta = fs::symlink_metadata(candidate).map_err(|_| not_allowed_msg.to_string())?;

    if initial_meta.file_type().is_symlink() || !initial_meta.is_file() {
        return Err(not_allowed_msg.to_string());
    }

    let canonical = fs::canonicalize(candidate).map_err(|_| not_allowed_msg.to_string())?;

    if !allowed_roots.iter().any(|root| canonical.starts_with(root)) {
        return Err(not_allowed_msg.to_string());
    }

    let mut open_opts = fs::OpenOptions::new();

    open_opts.read(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        open_opts.custom_flags(libc::O_NOFOLLOW);
    }

    let file = open_opts
        .open(&canonical)
        .map_err(|_| not_allowed_msg.to_string())?;

    let opened_meta = file.metadata().map_err(|_| not_allowed_msg.to_string())?;

    if !opened_meta.is_file() || opened_meta.len() == 0 {
        return Err(not_allowed_msg.to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        // Reject hard links (`nlink != 1`) and verify post-open identity to defeat symlink swaps.
        if opened_meta.nlink() != 1 {
            return Err(not_allowed_msg.to_string());
        }

        let current_meta =
            fs::symlink_metadata(&canonical).map_err(|_| not_allowed_msg.to_string())?;

        if current_meta.file_type().is_symlink()
            || current_meta.dev() != opened_meta.dev()
            || current_meta.ino() != opened_meta.ino()
        {
            return Err(not_allowed_msg.to_string());
        }
    }

    if opened_meta.len() as usize > max_bytes {
        return Err(format!(
            "File exceeds the {} KiB size limit.",
            max_bytes / 1024
        ));
    }

    let mut bytes = Vec::with_capacity((opened_meta.len() as usize).min(max_bytes + 1));

    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| not_allowed_msg.to_string())?;

    if bytes.len() > max_bytes {
        return Err(format!(
            "File exceeds the {} KiB size limit.",
            max_bytes / 1024
        ));
    }

    Ok((bytes, canonical))
}

fn read_allowed_html_file(
    raw_path: &str,
    grant: &BuiltinMcpGrant,
    allowed_roots: &[PathBuf],
) -> Result<String, String> {
    if !grant.allow_file_read {
        return Err("Reading local HTML files is disabled in read-only mode.".to_string());
    }

    let unreadable_msg = "Pass a readable absolute .html file inside the workspace or temp directory starting with <!doctype html> or <html>, or pass inline html instead.";

    let is_html_ext = |path: &Path| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
    };

    if !is_html_ext(Path::new(raw_path.trim())) {
        return Err(unreadable_msg.to_string());
    }

    let (bytes, canonical) = open_contained_regular_file(
        raw_path,
        allowed_roots,
        HTML_RENDER_MAX_SOURCE_BYTES,
        unreadable_msg,
    )?;

    if !is_html_ext(&canonical) || bytes.contains(&0) {
        return Err(unreadable_msg.to_string());
    }

    let html = String::from_utf8(bytes).map_err(|_| unreadable_msg.to_string())?;

    if !starts_like_html_document(&html) {
        return Err(unreadable_msg.to_string());
    }

    Ok(html)
}

fn starts_like_html_document(html: &str) -> bool {
    let trimmed = html.trim_start();

    if let Some(rest) = strip_ascii_prefix(trimmed, "<!doctype") {
        let after_ws = rest.trim_start();

        return strip_ascii_prefix(after_ws, "html").is_some_and(|tail| {
            tail.as_bytes()
                .first()
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>')
        });
    }

    strip_ascii_prefix(trimmed, "<html").is_some_and(|tail| {
        tail.as_bytes()
            .first()
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>')
    })
}

struct LocalImageMatch {
    start: usize,
    end: usize,
    path: String,
}

fn inline_local_raster_images(html: &str, allowed_roots: &[PathBuf]) -> Result<String, String> {
    let references = find_local_image_matches(html);

    if references.is_empty() {
        return Ok(html.to_string());
    }

    let mut unique_paths: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    for reference in &references {
        if seen.insert(reference.path.as_str()) {
            unique_paths.push(reference.path.as_str());
        }
    }

    if unique_paths.len() > MAX_LOCAL_IMAGES_PER_PAGE {
        return Err(format!(
            "HTML references too many local images (limit {MAX_LOCAL_IMAGES_PER_PAGE})."
        ));
    }

    let mut data_uri_by_path: HashMap<&str, String> = HashMap::with_capacity(unique_paths.len());
    let mut missing: Vec<&str> = Vec::new();

    for image_path in unique_paths {
        let not_allowed = format!("Local image could not be read: {image_path}");

        match open_contained_regular_file(
            image_path,
            allowed_roots,
            MAX_IMAGE_BLOB_BYTES,
            &not_allowed,
        ) {
            Ok((bytes, _)) => {
                let Some(mime) = sniff_image_media_type(&bytes) else {
                    missing.push(image_path);

                    continue;
                };

                if !matches!(
                    mime,
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                ) {
                    missing.push(image_path);

                    continue;
                }

                let encoded = BASE64_STANDARD.encode(&bytes);
                let data_uri = format!("data:{mime};base64,{encoded}");

                data_uri_by_path.insert(image_path, data_uri);
            }
            Err(err) if err.contains("size limit") => {
                return Err(err);
            }
            Err(_) => {
                missing.push(image_path);
            }
        }
    }

    if !missing.is_empty() {
        return Err(format!(
            "These local images could not be read or are not valid PNG/JPEG/WebP/GIF files inside the workspace: {}",
            missing.join(", ")
        ));
    }

    let mut assembled_bytes = html.len();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;

    for reference in &references {
        let Some(data_uri) = data_uri_by_path.get(reference.path.as_str()) else {
            continue;
        };

        let original_len = reference.end.saturating_sub(reference.start);

        assembled_bytes = assembled_bytes
            .saturating_add(data_uri.len())
            .saturating_sub(original_len);

        if assembled_bytes > HTML_RENDER_MAX_ASSEMBLED_BYTES {
            return Err(format!(
                "Assembled HTML with inlined images exceeds the {} MiB limit.",
                HTML_RENDER_MAX_ASSEMBLED_BYTES / (1024 * 1024)
            ));
        }

        out.push_str(&html[cursor..reference.start]);
        out.push_str(data_uri);

        cursor = reference.end;
    }

    out.push_str(&html[cursor..]);

    Ok(out)
}

/// Scans markup tags, `<style>`, and `<script>` blocks (skipping HTML comments and plain text
/// nodes) for quoted absolute local image paths or CSS `url(/path/to/img.png)` references.
fn find_local_image_matches(html: &str) -> Vec<LocalImageMatch> {
    let bytes = html.as_bytes();

    let mut matches = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };

        let pos = i + rel;

        // Skip HTML comments completely.
        if bytes[pos..].starts_with(b"<!--") {
            if let Some(end_rel) = bytes[pos + 4..].windows(3).position(|w| w == b"-->") {
                i = pos + 4 + end_rel + 3;
            } else {
                break;
            }

            continue;
        }

        // Find end of opening tag, respecting quotes.
        let mut tag_end = pos + 1;

        while tag_end < bytes.len() {
            match bytes[tag_end] {
                b'>' => break,
                b'"' | b'\'' => {
                    let quote = bytes[tag_end];

                    tag_end += 1;

                    while tag_end < bytes.len() && bytes[tag_end] != quote {
                        tag_end += 1;
                    }

                    if tag_end < bytes.len() {
                        tag_end += 1;
                    }
                }
                _ => tag_end += 1,
            }
        }

        let after_tag = (tag_end + 1).min(bytes.len());

        // Scan attributes inside this opening tag (decode HTML entities).
        if bytes.get(pos + 1).is_some_and(u8::is_ascii_alphabetic) {
            let mut name_end = pos + 2;

            while name_end < tag_end
                && (bytes[name_end].is_ascii_alphanumeric()
                    || matches!(bytes[name_end], b'-' | b':'))
            {
                name_end += 1;
            }

            let tag_name = &html[pos + 1..name_end];

            scan_local_image_refs_in_slice(html, name_end, tag_end, true, &mut matches);

            if tag_name.eq_ignore_ascii_case("script") || tag_name.eq_ignore_ascii_case("style") {
                let close_tag = format!("</{}", tag_name.to_ascii_lowercase());

                let content_end =
                    find_ascii_case_insensitive(html, after_tag, &close_tag).unwrap_or(bytes.len());

                scan_local_image_refs_in_slice(html, after_tag, content_end, false, &mut matches);

                i = bytes[content_end..]
                    .iter()
                    .position(|&b| b == b'>')
                    .map_or(bytes.len(), |r| content_end + r + 1);

                continue;
            }
        }

        i = after_tag;
    }

    matches
}

fn scan_local_image_refs_in_slice(
    html: &str,
    range_start: usize,
    range_end: usize,
    decode_html_entities: bool,
    out: &mut Vec<LocalImageMatch>,
) {
    const MAX_PATH_BYTES: usize = 2048;

    let bytes = html.as_bytes();

    let mut i = range_start;

    while i < range_end {
        let b = bytes[i];

        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            let content_start = i + 1;

            let mut end = content_start;

            while end < range_end
                && bytes[end] != quote
                && !matches!(bytes[end], b'\r' | b'\n')
                && end - content_start <= MAX_PATH_BYTES
            {
                end += 1;
            }

            if end < range_end && bytes[end] == quote {
                if let Some(normalized) =
                    normalize_local_image_candidate(&html[content_start..end], decode_html_entities)
                {
                    out.push(LocalImageMatch {
                        start: content_start,
                        end,
                        path: normalized,
                    });
                }

                i = end + 1;

                continue;
            }
        } else if (b == b'u' || b == b'U')
            && range_end - i >= 5
            && starts_with_ignore_ascii_case(&html[i..range_end], "url(")
        {
            let mut content_start = i + 4;

            while content_start < range_end && bytes[content_start].is_ascii_whitespace() {
                content_start += 1;
            }

            if content_start < range_end && !matches!(bytes[content_start], b'"' | b'\'' | b'`') {
                let mut end = content_start;

                while end < range_end
                    && !bytes[end].is_ascii_whitespace()
                    && !matches!(bytes[end], b')' | b'"' | b'\'' | b'`' | b'(')
                    && end - content_start <= MAX_PATH_BYTES
                {
                    end += 1;
                }

                let mut close = end;

                while close < range_end && bytes[close].is_ascii_whitespace() {
                    close += 1;
                }

                if close < range_end && bytes[close] == b')' {
                    if let Some(normalized) = normalize_local_image_candidate(
                        &html[content_start..end],
                        decode_html_entities,
                    ) {
                        out.push(LocalImageMatch {
                            start: content_start,
                            end,
                            path: normalized,
                        });
                    }

                    i = close + 1;

                    continue;
                }
            }
        }

        i += 1;
    }
}

fn normalize_local_image_candidate(raw: &str, decode_html_entities: bool) -> Option<String> {
    if raw.len() < 6 || raw.len() > 2048 {
        return None;
    }

    let is_abs_prefix = (raw.starts_with('/') && !raw.starts_with("//"))
        || (raw.len() >= 3 && is_windows_drive_path(raw));

    if !is_abs_prefix {
        return None;
    }

    let decoded = if decode_html_entities {
        decode_basic_html_attr(raw)
    } else {
        raw.to_string()
    };

    let normalized = unescape_windows_literal(&decoded);

    if is_network_or_device_path(&normalized) || !has_local_raster_image_ext(&normalized) {
        return None;
    }

    Some(normalized)
}

fn has_local_raster_image_ext(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };

    ext.eq_ignore_ascii_case("png")
        || ext.eq_ignore_ascii_case("jpg")
        || ext.eq_ignore_ascii_case("jpeg")
        || ext.eq_ignore_ascii_case("gif")
        || ext.eq_ignore_ascii_case("webp")
}

fn unescape_windows_literal(raw: &str) -> String {
    if is_windows_drive_path(raw) {
        raw.replace("\\\\", "\\")
    } else {
        raw.to_string()
    }
}

fn decode_basic_html_attr(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn find_ascii_case_insensitive(haystack: &str, from: usize, needle_lower: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle = needle_lower.as_bytes();

    if needle.is_empty() || from + needle.len() > hay.len() {
        return None;
    }

    hay[from..]
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
        .map(|rel| from + rel)
}

pub(crate) struct ParsedJsonRpcMessage<'a> {
    pub(crate) id: Option<Value>,
    pub(crate) method: &'a str,
    pub(crate) params: Option<&'a Value>,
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

fn parse_loopback_http_url(raw: &str) -> Result<Url, ChatError> {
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

        // Explicit NMD_MCP_BRIDGE_BIN override wins over sibling binary.
        assert_eq!(
            resolve_mcp_bridge_binary(Some(&app_exe), Some(&override_exe.to_string_lossy()), None),
            Some(override_exe.to_string_lossy().into_owned())
        );

        assert!(is_loopback_http_url("http://127.0.0.1:4321/mcp"));
        assert!(!is_loopback_http_url("https://mcp.example.com/mcp"));
    }

    #[test]
    fn html_render_injects_bootstrap_rejects_vh_and_inlines_workspace_png() {
        // Minimal valid 1x1 transparent PNG.
        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";

        let dir = TempDir::new().expect("temp dir");
        let workspace = dir.path().join("ws");
        let renders_dir = dir.path().join("renders");
        let outside = dir.path().join("outside");

        fs::create_dir_all(&workspace).expect("create ws");
        fs::create_dir_all(&outside).expect("create outside");

        let store = HtmlRenderStore::open(&renders_dir).expect("open store");

        let png_bytes = BASE64_STANDARD.decode(PNG_B64).expect("decode png");

        let img_path = workspace.join("chart.png");

        fs::write(&img_path, &png_bytes).expect("write png");

        let outside_img = outside.join("secret.png");

        fs::write(&outside_img, &png_bytes).expect("write outside png");

        let fake_img = workspace.join("fake.png");

        fs::write(&fake_img, b"not a real png").expect("write fake png");

        let grant = BuiltinMcpGrant {
            chat_id: ChatId::from("chat-sec-1"),
            workspace_roots: vec![workspace.clone()],
            allow_file_read: true,
        };

        // 1. Viewport height units must be rejected.
        let mut vh_args = Map::new();

        vh_args.insert("title".to_string(), json!("Bad Height"));

        vh_args.insert(
            "html".to_string(),
            json!("<style>body { min-height: 100vh; }</style><p>hi</p>"),
        );

        let err = execute_html_render(&vh_args, &grant, &store).unwrap_err();

        assert!(err.contains("100vh"), "unexpected error: {err}");

        // 2. Valid workspace PNG is inlined as data URI; commented paths are ignored.
        let img_str = img_path.to_string_lossy().to_string();
        let outside_str = outside_img.to_string_lossy().to_string();

        let mut ok_args = Map::new();

        ok_args.insert("title".to_string(), json!("With Image"));

        ok_args.insert(
            "html".to_string(),
            json!(format!(
                "<!doctype html><html><head></head><body><!-- <img src=\"{outside_str}\"> --><img src=\"{img_str}\" alt=\"Chart\"></body></html>"
            )),
        );

        let rendered = execute_html_render(&ok_args, &grant, &store).expect("render with image");
        let stored = store.get(&rendered.render_id).expect("stored html");

        assert!(stored.html.contains(r#"<style id="nmd-theme">"#));
        assert!(stored.html.contains("data:image/png;base64,"));
        assert!(!stored.html.contains(&img_str));

        // 3. Outside-workspace image in active markup must be rejected when not in extra roots.
        let mut outside_args = Map::new();

        outside_args.insert("title".to_string(), json!("Outside Image"));

        outside_args.insert(
            "html".to_string(),
            json!(format!(
                "<html><body><img src=\"{outside_str}\"></body></html>"
            )),
        );

        assert!(execute_html_render_with_extra_roots(&outside_args, &grant, &store, &[]).is_err());

        // 4. Non-image bytes masquerading as .png must be rejected.
        let mut fake_args = Map::new();

        fake_args.insert("title".to_string(), json!("Fake Image"));

        fake_args.insert(
            "html".to_string(),
            json!(format!(
                "<html><body><img src=\"{}\"></body></html>",
                fake_img.to_string_lossy()
            )),
        );

        assert!(execute_html_render(&fake_args, &grant, &store).is_err());

        // 5. HTML file lacking <!doctype html> / <html> prefix must be rejected.
        let bad_file = workspace.join("fragment.html");

        fs::write(&bad_file, "<div>fragment only</div>").expect("write fragment");

        let mut file_args = Map::new();

        file_args.insert("title".to_string(), json!("Fragment File"));

        file_args.insert(
            "path".to_string(),
            json!(bad_file.to_string_lossy().to_string()),
        );

        assert!(execute_html_render(&file_args, &grant, &store).is_err());

        // 6. Session quota resets on revoke_chat.
        let mut store_grants = GrantStore::new();

        let chat_id = ChatId::from("chat-quota");

        for i in 0..MAX_RENDERS_PER_SESSION {
            assert!(!store_grants.is_render_quota_reached(&chat_id));

            store_grants.record_render(&chat_id, HtmlRenderId::from(format!("{i:064x}")));
        }

        assert!(store_grants.is_render_quota_reached(&chat_id));

        store_grants.revoke_chat(&chat_id);

        assert!(!store_grants.is_render_quota_reached(&chat_id));
    }
}
