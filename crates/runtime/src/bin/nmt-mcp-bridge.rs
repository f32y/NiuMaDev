use std::env;
use std::process::ExitCode;

use nmt_runtime::builtin_mcp::{MCP_BRIDGE_TOKEN_ENV, MCP_BRIDGE_URL_ENV, McpBridgeHandler};
use rmcp::ServiceExt;
use rmcp::transport::io::stdio;

fn parse_url_arg() -> Option<String> {
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        if arg == "--url" {
            return args.next();
        }

        if let Some(inline) = arg.strip_prefix("--url=") {
            return Some(inline.to_string());
        }
    }

    env::var(MCP_BRIDGE_URL_ENV).ok()
}

#[tokio::main]
async fn main() -> ExitCode {
    let Some(endpoint_url) = parse_url_arg().filter(|url| !url.trim().is_empty()) else {
        eprintln!("nmt-mcp-bridge: missing --url <http://127.0.0.1:PORT/mcp>");

        return ExitCode::FAILURE;
    };

    let Ok(bearer_token) = env::var(MCP_BRIDGE_TOKEN_ENV) else {
        eprintln!("nmt-mcp-bridge: missing {MCP_BRIDGE_TOKEN_ENV} environment variable");

        return ExitCode::FAILURE;
    };

    let handler = match McpBridgeHandler::new(endpoint_url, bearer_token) {
        Ok(handler) => handler,
        Err(error) => {
            eprintln!("nmt-mcp-bridge: invalid configuration: {error}");

            return ExitCode::FAILURE;
        }
    };

    let running = match handler.serve(stdio()).await {
        Ok(running) => running,
        Err(error) => {
            eprintln!("nmt-mcp-bridge: failed starting MCP stdio transport: {error}");

            return ExitCode::FAILURE;
        }
    };

    if let Err(error) = running.waiting().await {
        eprintln!("nmt-mcp-bridge: stdio session terminated with error: {error}");

        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
