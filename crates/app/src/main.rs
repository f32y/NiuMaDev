#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use std::env;
use std::process::ExitCode;
use std::time::Instant;

use mimalloc::MiMalloc;
use nmd_app::{
    AWAIT_EXIT_FLAG, CliAction, enqueue_cli_action, forward_cli_action_to_primary, init_logging,
    parse_startup_cli_action, resolve_data_dir, run_application, try_become_primary_instance,
};
use nmd_profiling::allocation::ProfilingAllocator;
use nmd_runtime::builtin_mcp::{
    MCP_BRIDGE_TOKEN_ENV, parse_mcp_bridge_url_arg, run_mcp_stdio_bridge,
};
use nmd_updater::{cleanup_startup_update, wait_for_startup_predecessor};
use tokio::runtime::Builder;
use tracing::warn;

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

    // Wait for a relaunching predecessor to exit before competing for the single-instance mutex,
    // so an updated build does not forward to the outgoing process and terminate.
    wait_for_startup_predecessor(env::args().skip(1), AWAIT_EXIT_FLAG);

    let (argv_action, argv_error) = match parse_startup_cli_action(env::args().skip(1)) {
        Some(Ok(action)) => (Some(action), None),
        Some(Err(error)) => (Some(CliAction::Activate), Some(error)),
        None => (None, None),
    };

    let mut pipe_error = None;

    if !try_become_primary_instance() {
        let action = argv_action.clone().unwrap_or(CliAction::Activate);

        match forward_cli_action_to_primary(&action) {
            Ok(()) => return ExitCode::SUCCESS,
            Err(error) => pipe_error = Some(error),
        }
    }

    let data_dir = resolve_data_dir();
    let _log_guard = init_logging(&data_dir);

    if let Some(error) = argv_error {
        warn!(error, "ignoring invalid startup CLI action");
    }

    if let Some(error) = pipe_error {
        warn!(
            ?error,
            "primary instance IPC pipe unreachable; starting fresh instance"
        );
    }

    cleanup_startup_update(Some(&data_dir.join("updates")));

    if let Some(action) = argv_action {
        enqueue_cli_action(action);
    }

    run_application(started_at);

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
