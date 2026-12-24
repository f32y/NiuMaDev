//! Loopback-only HTTP MCP server exposing built-in UI tools (such as `html_render`) with
//! per-chat 256-bit Bearer grants, Origin/Host checks, and bounded request bodies.

pub use self::html_render::{
    HTML_RENDER_MAX_SOURCE_BYTES, HTML_RENDER_TOOL_NAME, html_render_tool_definition,
};

mod html_render;
mod local_images;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::mem::take;
use std::path::PathBuf;
use std::sync::Arc;

use bytes::Bytes;
use gpui_tokio::spawn_blocking;
use http::header::{AUTHORIZATION, ORIGIN};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1::Builder as Http1ServerBuilder;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use nmd_base::id::{BotId, ChatId, HtmlRenderId, McpServerId};
use nmd_protocol::bot::{BotSessionMeta, BotSessionMode};
use nmd_storage::html_render_store::HtmlRenderStore;
use nmd_storage::mcp::{McpKeyValueEntry, McpServerConfig, McpServerScope, McpTransportConfig};
use parking_lot::{Mutex, RwLock};
use rmcp::model::{CallToolResult, ContentBlock, Tool};
use serde_json::{Map, Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use self::html_render::execute_html_render;
use super::http_rpc::{
    HTTP_IO_TIMEOUT, MAX_HTTP_HEADER_BYTES, MAX_MCP_REQUEST_BODY_BYTES, build_empty_response,
    build_json_response, constant_time_eq, generate_bearer_token, is_allowed_host, json_rpc_error,
    json_rpc_result, parse_bearer_header, parse_json_rpc_message, read_mcp_post_json,
};
use crate::agent_client::BoxFuture;
use crate::error::ChatError;

pub const HTML_RENDER_MCP_SERVER_NAME: &str = "niumadev_ui";

const MCP_PATH: &str = "/mcp";
const DEFAULT_MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const MAX_RENDERS_PER_SESSION: usize = 100;

/// Bot identity and session execution mode attached to a built-in MCP grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotMcpContext {
    pub bot_id: BotId,
    pub mode: BotSessionMode,
}

impl From<&BotSessionMeta> for BotMcpContext {
    fn from(meta: &BotSessionMeta) -> Self {
        Self {
            bot_id: meta.bot_id.clone(),
            mode: meta.mode,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BuiltinMcpGrant {
    pub chat_id: ChatId,
    pub workspace_roots: Vec<PathBuf>,
    pub allow_file_read: bool,
    pub bot_context: Option<BotMcpContext>,
}

/// Extension trait for registering additional built-in MCP tools alongside `html_render`.
pub trait BuiltinToolProvider: Send + Sync + 'static {
    fn list_tools(&self, grant: &BuiltinMcpGrant) -> Vec<Tool>;

    fn call_tool<'a>(
        &'a self,
        name: &'a str,
        args: Map<String, Value>,
        grant: &'a BuiltinMcpGrant,
    ) -> BoxFuture<'a, Option<CallToolResult>>;
}

pub(crate) type SharedBuiltinToolProviders = Arc<RwLock<Vec<Arc<dyn BuiltinToolProvider>>>>;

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

/// Loopback-only HTTP MCP server exposing built-in UI and runtime tools with per-chat
/// 256-bit Bearer tokens, Origin/Host checks, and bounded request bodies.
pub struct BuiltinMcpServer {
    port: u16,
    url: String,
    grants: Arc<Mutex<GrantStore>>,
    tool_providers: SharedBuiltinToolProviders,
    shutdown_tx: Mutex<Option<oneshot::Sender<()>>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl BuiltinMcpServer {
    pub async fn start(html_renders: Arc<HtmlRenderStore>) -> Result<Arc<Self>, ChatError> {
        Self::start_with_providers(html_renders, Arc::new(RwLock::new(Vec::new()))).await
    }

    pub(crate) async fn start_with_providers(
        html_renders: Arc<HtmlRenderStore>,
        tool_providers: SharedBuiltinToolProviders,
    ) -> Result<Arc<Self>, ChatError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}{MCP_PATH}");
        let grants = Arc::new(Mutex::new(GrantStore::new()));

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let loop_grants = Arc::clone(&grants);
        let loop_renders = Arc::clone(&html_renders);
        let loop_providers = Arc::clone(&tool_providers);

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
                        let conn_providers = Arc::clone(&loop_providers);

                        tokio::spawn(async move {
                            let _ = handle_connection(
                                stream,
                                port,
                                conn_grants,
                                conn_renders,
                                conn_providers,
                            )
                            .await;
                        });
                    }
                }
            }
        });

        Ok(Arc::new(Self {
            port,
            url,
            grants,
            tool_providers,
            shutdown_tx: Mutex::new(Some(shutdown_tx)),
            accept_task: Mutex::new(Some(task)),
        }))
    }

    pub fn register_tool_provider(&self, provider: Arc<dyn BuiltinToolProvider>) {
        self.tool_providers.write().push(provider);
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

async fn handle_connection(
    stream: TcpStream,
    listening_port: u16,
    grants: Arc<Mutex<GrantStore>>,
    html_renders: Arc<HtmlRenderStore>,
    tool_providers: SharedBuiltinToolProviders,
) -> Result<(), ChatError> {
    let io = TokioIo::new(stream);

    let service = service_fn(move |req: Request<Incoming>| {
        let grants = Arc::clone(&grants);
        let html_renders = Arc::clone(&html_renders);
        let tool_providers = Arc::clone(&tool_providers);

        async move {
            Ok::<Response<Full<Bytes>>, Infallible>(
                handle_http_request(req, listening_port, grants, html_renders, tool_providers)
                    .await,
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
    tool_providers: SharedBuiltinToolProviders,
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
            if let Some(reply) =
                dispatch_json_rpc(&item, &grant, &grants, &html_renders, &tool_providers).await
            {
                replies.push(reply);
            }
        }

        return if replies.is_empty() {
            build_empty_response(StatusCode::ACCEPTED, None)
        } else {
            build_json_response(StatusCode::OK, &Value::Array(replies))
        };
    }

    match dispatch_json_rpc(&body_json, &grant, &grants, &html_renders, &tool_providers).await {
        Some(reply) => build_json_response(StatusCode::OK, &reply),
        None => build_empty_response(StatusCode::ACCEPTED, None),
    }
}

async fn dispatch_json_rpc(
    raw: &Value,
    grant: &BuiltinMcpGrant,
    grants: &Arc<Mutex<GrantStore>>,
    html_renders: &Arc<HtmlRenderStore>,
    tool_providers: &SharedBuiltinToolProviders,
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
            if grant
                .bot_context
                .as_ref()
                .is_some_and(|ctx| !ctx.mode.allows_any_tools())
            {
                return Some(json_rpc_result(req_id, json!({ "tools": [] })));
            }

            let mut tools = vec![html_render_tool_definition()];

            let providers = tool_providers.read().clone();

            for provider in &providers {
                tools.extend(provider.list_tools(grant));
            }

            Some(json_rpc_result(req_id, json!({ "tools": tools })))
        }
        "tools/call" => Some(
            handle_tools_call(req_id, params, grant, grants, html_renders, tool_providers).await,
        ),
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
    tool_providers: &SharedBuiltinToolProviders,
) -> Value {
    let Some(params_obj) = params.and_then(Value::as_object) else {
        return json_rpc_error(req_id, -32602, "Invalid tools/call parameters");
    };

    let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
        return json_rpc_error(req_id, -32602, "Invalid tools/call parameters");
    };

    if grant
        .bot_context
        .as_ref()
        .is_some_and(|ctx| !ctx.mode.allows_any_tools())
    {
        let result = CallToolResult::error(vec![ContentBlock::text(
            "Tool calls are disabled for this reply-only session.",
        )]);

        return json_rpc_result(req_id, serde_json::to_value(result).unwrap_or(Value::Null));
    }

    let mut args = params_obj
        .get("arguments")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(Map::new);

    if tool_name != HTML_RENDER_TOOL_NAME {
        let providers = tool_providers.read().clone();
        let provider_count = providers.len();

        for (index, provider) in providers.into_iter().enumerate() {
            let call_args = if index + 1 < provider_count {
                args.clone()
            } else {
                take(&mut args)
            };

            if let Some(result) = provider.call_tool(tool_name, call_args, grant).await {
                return json_rpc_result(
                    req_id,
                    serde_json::to_value(result).unwrap_or(Value::Null),
                );
            }
        }

        let error_result = CallToolResult::error(vec![ContentBlock::text(format!(
            "Unknown tool: {tool_name}"
        ))]);

        return json_rpc_result(
            req_id,
            serde_json::to_value(error_result).unwrap_or(Value::Null),
        );
    }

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
