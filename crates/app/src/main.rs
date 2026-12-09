#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::env;
use std::process::ExitCode;
use std::time::Instant;

use mimalloc::MiMalloc;
use nmd_profiling::allocation::ProfilingAllocator;
use nmd_runtime::builtin_mcp::{
    MCP_BRIDGE_TOKEN_ENV, parse_mcp_bridge_url_arg, run_mcp_stdio_bridge,
};
use tokio::runtime::Builder;

#[global_allocator]
static GLOBAL_ALLOCATOR: ProfilingAllocator<MiMalloc> = ProfilingAllocator::new(MiMalloc);

fn main() -> ExitCode {
    if let Some(endpoint_url) = parse_mcp_bridge_url_arg(env::args().skip(1))
        && let Ok(bearer_token) = env::var(MCP_BRIDGE_TOKEN_ENV)
        && !bearer_token.trim().is_empty()
    {
        return run_inline_mcp_stdio_bridge(endpoint_url, bearer_token);
    }

    let started_at = Instant::now();
    let data_dir = nmd_app::resolve_data_dir();
    let _log_guard = nmd_app::init_logging(&data_dir);

    nmd_updater::settle_startup_update(Some(&data_dir));

    nmd_app::run_application(started_at);

    ExitCode::SUCCESS
}

fn run_inline_mcp_stdio_bridge(endpoint_url: String, bearer_token: String) -> ExitCode {
    let runtime = match Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("NiuMaDev MCP stdio bridge: failed to build Tokio runtime: {error}");

            return ExitCode::FAILURE;
        }
    };

    match runtime.block_on(run_mcp_stdio_bridge(endpoint_url, bearer_token)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("NiuMaDev MCP stdio bridge: {error}");

            ExitCode::FAILURE
        }
    }
}
