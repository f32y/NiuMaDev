use std::env;
use std::process::ExitCode;

use nmt_runtime::builtin_mcp::{
    MCP_BRIDGE_TOKEN_ENV, MCP_BRIDGE_URL_ENV, parse_mcp_bridge_url_arg, run_mcp_stdio_bridge,
};

#[tokio::main]
async fn main() -> ExitCode {
    let endpoint_url = parse_mcp_bridge_url_arg(env::args().skip(1))
        .or_else(|| env::var(MCP_BRIDGE_URL_ENV).ok())
        .filter(|url| !url.trim().is_empty());

    let Some(endpoint_url) = endpoint_url else {
        eprintln!("nmt-mcp-bridge: missing --url <http://127.0.0.1:PORT/mcp>");

        return ExitCode::FAILURE;
    };

    let Ok(bearer_token) = env::var(MCP_BRIDGE_TOKEN_ENV) else {
        eprintln!("nmt-mcp-bridge: missing {MCP_BRIDGE_TOKEN_ENV} environment variable");

        return ExitCode::FAILURE;
    };

    if let Err(error) = run_mcp_stdio_bridge(endpoint_url, bearer_token).await {
        eprintln!("nmt-mcp-bridge: {error}");

        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
