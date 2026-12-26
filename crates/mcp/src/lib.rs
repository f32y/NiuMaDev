//! Built-in UI MCP server, stdio bridge, shared MCP daemon/proxy service, and loopback HTTP/JSON-RPC utilities.

pub use self::bridge::{
    MCP_BRIDGE_BIN_ENV, MCP_BRIDGE_BINARY_NAME, MCP_BRIDGE_TOKEN_ENV, MCP_BRIDGE_URL_ENV,
    McpBridgeHandler, discover_mcp_bridge_binary, parse_mcp_bridge_url_arg,
    resolve_mcp_bridge_binary, run_mcp_stdio_bridge,
};
pub use self::builtin::{
    BotMcpContext, BuiltinMcpEndpoint, BuiltinMcpGrant, BuiltinMcpServer, BuiltinToolProvider,
    HTML_RENDER_MAX_SOURCE_BYTES, HTML_RENDER_MCP_SERVER_NAME, HTML_RENDER_TOOL_NAME,
    html_render_tool_definition,
};
pub use self::http_rpc::{
    MAX_MCP_REQUEST_BODY_BYTES, is_loopback_http_url, post_mcp_loopback_request,
};
pub use self::probe::{
    PORT_PLACEHOLDER, apply_mcp_env_entries, resolve_mcp_executable, resolve_mcp_launch_env,
    uses_managed_port,
};
pub use self::shared::{SharedMcpActorRunner, SharedMcpService, SharedMcpState, SharedMcpStatus};

pub mod bridge;
pub mod builtin;
pub mod http_rpc;
pub mod probe;
pub mod shared;
