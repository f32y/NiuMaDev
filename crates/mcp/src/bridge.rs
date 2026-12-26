//! Stdio-to-HTTP MCP bridge (`nmd-mcp-bridge`) CLI parsing, binary discovery, and `rmcp` server handler.

use std::collections::BTreeMap;
use std::env;
use std::path::Path;

use nmd_agent_core::error::ChatError;
use nmd_platform::login_env::LoginShellEnv;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::io::stdio;
use rmcp::{ErrorData as McpError, ServiceExt};
use serde_json::{Value, json};

use super::builtin::HTML_RENDER_MCP_SERVER_NAME;
use super::http_rpc::{parse_loopback_http_url, post_mcp_loopback_request};

pub const MCP_BRIDGE_URL_ENV: &str = "NMD_MCP_URL";
pub const MCP_BRIDGE_TOKEN_ENV: &str = "NMD_MCP_TOKEN";
pub const MCP_BRIDGE_BIN_ENV: &str = "NMD_MCP_BRIDGE_BIN";
pub const MCP_BRIDGE_BINARY_NAME: &str = "nmd-mcp-bridge";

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
        let mut env_map = BTreeMap::new();
        env_map.insert("PATH".to_string(), raw_path.to_string());

        if let Some(resolved) = LoginShellEnv::resolve_executable(&binary_filename, &env_map) {
            return Some(resolved.to_string_lossy().into_owned());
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

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn resolve_mcp_bridge_binary_finds_executable_on_path() {
        let dir = TempDir::new().expect("temp dir");

        let binary_name = if cfg!(windows) {
            format!("{MCP_BRIDGE_BINARY_NAME}.exe")
        } else {
            MCP_BRIDGE_BINARY_NAME.to_string()
        };

        let bin_path = dir.path().join(&binary_name);
        fs::write(&bin_path, b"#!/bin/sh\n").expect("write bridge binary");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut perms = fs::metadata(&bin_path).expect("metadata").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin_path, perms).expect("chmod");
        }

        let resolved = resolve_mcp_bridge_binary(None, None, Some(&dir.path().to_string_lossy()));
        assert_eq!(resolved, Some(bin_path.to_string_lossy().into_owned()));
    }
}
