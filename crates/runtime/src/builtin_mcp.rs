use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs, str};

use nmt_protocol::chat::{
    HTML_RENDER_DEFAULT_HEIGHT, HTML_RENDER_MAX_HEIGHT, HTML_RENDER_MAX_TITLE_LENGTH,
    HTML_RENDER_MIN_HEIGHT, HtmlRenderRef, clamp_html_render_height,
};
use nmt_protocol::id::{ChatId, McpServerId};
use nmt_protocol::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use nmt_storage::html_render_store::HtmlRenderStore;
use parking_lot::Mutex;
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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::error::RuntimeError;

pub const HTML_RENDER_MCP_SERVER_NAME: &str = "niumaterm_ui";
pub const HTML_RENDER_TOOL_NAME: &str = "html_render";
pub const HTML_RENDER_MAX_SOURCE_BYTES: usize = 512 * 1024;
pub const MAX_MCP_REQUEST_BODY_BYTES: usize = 1024 * 1024;
pub const MCP_BRIDGE_URL_ENV: &str = "NMT_MCP_URL";
pub const MCP_BRIDGE_TOKEN_ENV: &str = "NMT_MCP_TOKEN";
pub const MCP_BRIDGE_BIN_ENV: &str = "NMT_MCP_BRIDGE_BIN";
pub const MCP_BRIDGE_BINARY_NAME: &str = "nmt-mcp-bridge";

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
/// `NiumaTerm` app binary itself (which supports `--url` + `NMT_MCP_TOKEN` bridge mode inline).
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
            .is_some_and(|stem| stem.eq_ignore_ascii_case("niumaterm"))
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

/// Official `rmcp` stdio `ServerHandler` used by the `nmt-mcp-bridge` helper binary to expose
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
    let (host, port, path) = parse_loopback_http_url(endpoint_url)?;
    let body = serde_json::to_vec(payload)?;

    let mut stream = timeout(HTTP_IO_TIMEOUT, TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| RuntimeError::internal("Timed out connecting to built-in MCP server"))??;

    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nAuthorization: Bearer {bearer_token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );

    timeout(HTTP_IO_TIMEOUT, stream.write_all(request.as_bytes()))
        .await
        .map_err(|_| RuntimeError::internal("Timed out writing MCP request headers"))??;

    timeout(HTTP_IO_TIMEOUT, stream.write_all(&body))
        .await
        .map_err(|_| RuntimeError::internal("Timed out writing MCP request body"))??;

    let mut raw_response = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let read_len = timeout(HTTP_IO_TIMEOUT, stream.read(&mut chunk))
            .await
            .map_err(|_| RuntimeError::internal("Timed out reading MCP server response"))??;

        if read_len == 0 {
            break;
        }

        raw_response.extend_from_slice(&chunk[..read_len]);

        if raw_response.len() > MAX_MCP_REQUEST_BODY_BYTES + MAX_HTTP_HEADER_BYTES {
            return Err(RuntimeError::internal(
                "MCP server response exceeded size cap",
            ));
        }
    }

    let Some(header_end) = find_header_end(&raw_response) else {
        return Err(RuntimeError::internal(
            "Malformed HTTP response from MCP server",
        ));
    };

    let header_text = str::from_utf8(&raw_response[..header_end])
        .map_err(|_| RuntimeError::internal("Non-UTF-8 HTTP response header"))?;

    let status_code = header_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| RuntimeError::internal("Invalid HTTP status line"))?;

    let body_bytes = &raw_response[header_end + 4..];

    if status_code == 202 || status_code == 204 {
        return Ok(Value::Null);
    }

    if !(200..300).contains(&status_code) {
        let message = String::from_utf8_lossy(body_bytes);

        return Err(RuntimeError::internal(format!(
            "Built-in MCP server returned HTTP {status_code}: {message}"
        )));
    }

    let parsed: Value = serde_json::from_slice(body_bytes)?;

    Ok(parsed)
}

struct ParsedHttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

enum HttpParseError {
    BadRequest(&'static str),
    PayloadTooLarge,
}

async fn handle_connection(
    mut stream: TcpStream,
    listening_port: u16,
    grants: Arc<Mutex<GrantStore>>,
    html_renders: Arc<HtmlRenderStore>,
) -> Result<(), RuntimeError> {
    let parsed = match read_http_request(&mut stream).await {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err(HttpParseError::PayloadTooLarge) => {
            write_json_response(
                &mut stream,
                413,
                "Payload Too Large",
                &json_rpc_error(Value::Null, -32600, "Request body too large"),
            )
            .await?;

            return Ok(());
        }
        Err(HttpParseError::BadRequest(msg)) => {
            write_json_response(
                &mut stream,
                400,
                "Bad Request",
                &json_rpc_error(Value::Null, -32700, msg),
            )
            .await?;

            return Ok(());
        }
    };

    if parsed.headers.contains_key("origin") || !is_allowed_host(&parsed.headers, listening_port) {
        write_json_response(
            &mut stream,
            403,
            "Forbidden",
            &json!({ "error": "Forbidden" }),
        )
        .await?;

        return Ok(());
    }

    let pathname = parsed.target.split('?').next().unwrap_or("");

    if pathname != MCP_PATH {
        write_json_response(
            &mut stream,
            404,
            "Not Found",
            &json!({ "error": "Not found" }),
        )
        .await?;

        return Ok(());
    }

    let grant = parsed
        .headers
        .get("authorization")
        .and_then(|value| parse_bearer_header(value))
        .and_then(|token| grants.lock().authenticate(token));

    let Some(grant) = grant else {
        write_json_response(
            &mut stream,
            401,
            "Unauthorized",
            &json!({ "error": "Unauthorized" }),
        )
        .await?;

        return Ok(());
    };

    if parsed.method == "DELETE" {
        write_empty_response(&mut stream, 204, "No Content", None).await?;

        return Ok(());
    }

    if parsed.method != "POST" {
        write_empty_response(&mut stream, 405, "Method Not Allowed", Some("POST, DELETE")).await?;

        return Ok(());
    }

    let body_json: Value = match serde_json::from_slice(&parsed.body) {
        Ok(val) => val,
        Err(_) => {
            write_json_response(
                &mut stream,
                400,
                "Bad Request",
                &json_rpc_error(Value::Null, -32700, "Invalid JSON"),
            )
            .await?;

            return Ok(());
        }
    };

    if let Value::Array(batch) = body_json {
        let mut replies = Vec::new();

        for item in batch {
            if let Some(reply) = dispatch_json_rpc(&item, &grant, &html_renders) {
                replies.push(reply);
            }
        }

        if replies.is_empty() {
            write_empty_response(&mut stream, 202, "Accepted", None).await?;
        } else {
            write_json_response(&mut stream, 200, "OK", &Value::Array(replies)).await?;
        }

        return Ok(());
    }

    match dispatch_json_rpc(&body_json, &grant, &html_renders) {
        Some(reply) => {
            write_json_response(&mut stream, 200, "OK", &reply).await?;
        }
        None => {
            write_empty_response(&mut stream, 202, "Accepted", None).await?;
        }
    }

    Ok(())
}

async fn read_http_request(
    stream: &mut TcpStream,
) -> Result<Option<ParsedHttpRequest>, HttpParseError> {
    let mut buffer = Vec::with_capacity(2048);
    let mut temp = [0u8; 4096];

    let header_end = loop {
        if let Some(pos) = find_header_end(&buffer) {
            break pos;
        }

        if buffer.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(HttpParseError::BadRequest("HTTP headers exceed size limit"));
        }

        let read_len = timeout(HTTP_IO_TIMEOUT, stream.read(&mut temp))
            .await
            .map_err(|_| HttpParseError::BadRequest("Timed out reading request"))?
            .map_err(|_| HttpParseError::BadRequest("Failed reading socket"))?;

        if read_len == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }

            return Err(HttpParseError::BadRequest("Unexpected EOF in HTTP headers"));
        }

        buffer.extend_from_slice(&temp[..read_len]);
    };

    let header_text = str::from_utf8(&buffer[..header_end])
        .map_err(|_| HttpParseError::BadRequest("Invalid UTF-8 in HTTP headers"))?;

    let mut lines = header_text.split("\r\n");

    let request_line = lines
        .next()
        .ok_or(HttpParseError::BadRequest("Missing HTTP request line"))?;

    let mut parts = request_line.split_whitespace();

    let method = parts
        .next()
        .ok_or(HttpParseError::BadRequest("Missing HTTP method"))?
        .to_string();

    let target = parts
        .next()
        .ok_or(HttpParseError::BadRequest("Missing HTTP request target"))?
        .to_string();

    let mut headers = HashMap::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }

        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpParseError::BadRequest("Malformed HTTP header"));
        };

        headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
    }

    let body_start = header_end + 4;
    let initial_body = buffer[body_start..].to_vec();

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|val| val.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        read_chunked_body(stream, initial_body).await?
    } else if let Some(len_str) = headers.get("content-length") {
        let content_length = len_str
            .parse::<usize>()
            .map_err(|_| HttpParseError::BadRequest("Invalid Content-Length"))?;

        if content_length > MAX_MCP_REQUEST_BODY_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }

        read_fixed_body(stream, initial_body, content_length).await?
    } else {
        if initial_body.len() > MAX_MCP_REQUEST_BODY_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }

        initial_body
    };

    Ok(Some(ParsedHttpRequest {
        method,
        target,
        headers,
        body,
    }))
}

async fn read_fixed_body(
    stream: &mut TcpStream,
    mut body: Vec<u8>,
    content_length: usize,
) -> Result<Vec<u8>, HttpParseError> {
    if body.len() > content_length {
        body.truncate(content_length);

        return Ok(body);
    }

    body.reserve(content_length.saturating_sub(body.len()));

    let mut temp = [0u8; 4096];

    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(temp.len());

        let read_len = timeout(HTTP_IO_TIMEOUT, stream.read(&mut temp[..to_read]))
            .await
            .map_err(|_| HttpParseError::BadRequest("Timed out reading request body"))?
            .map_err(|_| HttpParseError::BadRequest("Failed reading request body"))?;

        if read_len == 0 {
            return Err(HttpParseError::BadRequest("Unexpected EOF in request body"));
        }

        body.extend_from_slice(&temp[..read_len]);
    }

    Ok(body)
}

async fn read_chunked_body(
    stream: &mut TcpStream,
    mut raw: Vec<u8>,
) -> Result<Vec<u8>, HttpParseError> {
    let mut decoded = Vec::new();
    let mut cursor = 0usize;
    let mut temp = [0u8; 4096];

    loop {
        let line_end = loop {
            if let Some(offset) = find_crlf(&raw[cursor..]) {
                break cursor + offset;
            }

            let read_len = timeout(HTTP_IO_TIMEOUT, stream.read(&mut temp))
                .await
                .map_err(|_| HttpParseError::BadRequest("Timed out reading chunk header"))?
                .map_err(|_| HttpParseError::BadRequest("Failed reading chunk header"))?;

            if read_len == 0 {
                return Err(HttpParseError::BadRequest("Unexpected EOF in chunked body"));
            }

            raw.extend_from_slice(&temp[..read_len]);

            if raw.len().saturating_sub(cursor) > MAX_MCP_REQUEST_BODY_BYTES + 1024 {
                return Err(HttpParseError::PayloadTooLarge);
            }
        };

        let size_line = str::from_utf8(&raw[cursor..line_end])
            .map_err(|_| HttpParseError::BadRequest("Invalid UTF-8 chunk size"))?;

        let size_hex = size_line.split(';').next().unwrap_or("").trim();

        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| HttpParseError::BadRequest("Invalid hex chunk size"))?;

        cursor = line_end + 2;

        if chunk_size == 0 {
            break;
        }

        if decoded.len().saturating_add(chunk_size) > MAX_MCP_REQUEST_BODY_BYTES {
            return Err(HttpParseError::PayloadTooLarge);
        }

        let needed = cursor + chunk_size + 2;

        while raw.len() < needed {
            let read_len = timeout(HTTP_IO_TIMEOUT, stream.read(&mut temp))
                .await
                .map_err(|_| HttpParseError::BadRequest("Timed out reading chunk payload"))?
                .map_err(|_| HttpParseError::BadRequest("Failed reading chunk payload"))?;

            if read_len == 0 {
                return Err(HttpParseError::BadRequest(
                    "Unexpected EOF in chunk payload",
                ));
            }

            raw.extend_from_slice(&temp[..read_len]);
        }

        decoded.extend_from_slice(&raw[cursor..cursor + chunk_size]);

        cursor += chunk_size + 2;
    }

    Ok(decoded)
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

async fn write_json_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    payload: &Value,
) -> Result<(), RuntimeError> {
    let body = serde_json::to_vec(payload)?;

    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );

    stream.write_all(header.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.flush().await?;

    Ok(())
}

async fn write_empty_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    allow: Option<&str>,
) -> Result<(), RuntimeError> {
    let allow_line = allow.map_or_else(String::new, |val| format!("Allow: {val}\r\n"));

    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n{allow_line}Content-Length: 0\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
    );

    stream.write_all(header.as_bytes()).await?;
    stream.flush().await?;

    Ok(())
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

fn is_allowed_host(headers: &HashMap<String, String>, listening_port: u16) -> bool {
    let Some(host) = headers.get("host") else {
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

fn parse_loopback_http_url(url: &str) -> Result<(String, u16, String), RuntimeError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| RuntimeError::invalid_request("MCP endpoint URL must use http://"))?;

    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };

    let (host, port_str) = authority
        .rsplit_once(':')
        .ok_or_else(|| RuntimeError::invalid_request("MCP endpoint URL must specify a port"))?;

    let lower_host = host.to_ascii_lowercase();

    if lower_host != "127.0.0.1" && lower_host != "localhost" && lower_host != "[::1]" {
        return Err(RuntimeError::invalid_request(
            "MCP endpoint URL must point to loopback host",
        ));
    }

    let port = port_str
        .parse::<u16>()
        .map_err(|_| RuntimeError::invalid_request("Invalid MCP endpoint port"))?;

    Ok((host.to_string(), port, path.to_string()))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|window| window == b"\r\n")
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
            "NiumaTerm.exe"
        } else {
            "NiumaTerm"
        };

        let bridge_name = if cfg!(windows) {
            "nmt-mcp-bridge.exe"
        } else {
            "nmt-mcp-bridge"
        };

        let app_exe = dir.path().join(app_name);
        let override_exe = dir.path().join("custom-bridge.exe");

        fs::write(&app_exe, b"").expect("write fake app");
        fs::write(&override_exe, b"").expect("write fake override");

        // Without sibling or override, NiumaTerm executable serves the stdio bridge itself.
        let fallback = resolve_mcp_bridge_binary(Some(&app_exe), None, None);

        assert_eq!(fallback, Some(app_exe.to_string_lossy().into_owned()));

        // Non-NiumaTerm executables (such as cargo test runners) must not self-fallback.
        let test_exe = dir.path().join("nmt_app-deadbeef.exe");

        fs::write(&test_exe, b"").expect("write fake test runner");

        assert_eq!(resolve_mcp_bridge_binary(Some(&test_exe), None, None), None);

        // Once sibling nmt-mcp-bridge exists, it takes priority over the app binary fallback.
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
