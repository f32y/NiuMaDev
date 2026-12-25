//! Backend launcher for shared Stdio-to-HTTP proxies and managed external HTTP/SSE MCP servers.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nmd_agent_core::error::ChatError;
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use nmd_agent_core::utils::extract_http_host_port;
use nmd_base::format::sanitize_ascii_ident;
use nmd_platform::login_env::{LoginShellEnv, set_env_key};
use nmd_platform::path::resolve_home_dir;
use nmd_storage::mcp::{
    McpKeyValueEntry, McpManagedLaunch, McpServerConfig, McpServerScope, McpTransportConfig,
};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};
use tracing::info;

use super::gateway::SharedMcpHttpGateway;
use super::stdio_proxy::{StdioMcpUpstream, append_stderr, format_stderr_tail};
use super::{
    ActorInternalEvent, HostedHttpInstance, RunningBackend, SharedMcpState, StartedInstance,
};
use crate::http_rpc::generate_bearer_token;

const DEFAULT_HOSTED_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const EXTERNAL_PROBE_TIMEOUT: Duration = Duration::from_millis(300);
const HOSTED_POLL_INTERVAL: Duration = Duration::from_millis(100);
const PORT_PLACEHOLDER: &str = "${PORT}";

pub(super) async fn start_shared_instance(
    server: McpServerConfig,
    cwd: Option<PathBuf>,
    gateway: Option<Arc<SharedMcpHttpGateway>>,
    generation: u64,
    internal_tx: mpsc::UnboundedSender<ActorInternalEvent>,
) -> Result<StartedInstance, String> {
    match &server.transport {
        McpTransportConfig::Stdio {
            command,
            args,
            env,
            share_via_http: true,
        } => {
            let gateway =
                gateway.ok_or_else(|| "Local HTTP MCP gateway unavailable".to_string())?;
            let server_id = server.id.clone();
            let exit_tx = internal_tx.clone();
            let exit_sid = server_id.clone();

            let upstream = StdioMcpUpstream::start(command, args, env, cwd, move |reason| {
                let _ = exit_tx.send(ActorInternalEvent::ProcessExited {
                    server_id: exit_sid,
                    generation,
                    reason,
                });
            })
            .await
            .map_err(|err| err.to_string())?;

            let token = generate_bearer_token().map_err(|err| err.to_string())?;
            let route_id = sanitize_route_id(server.id.as_str());
            let endpoint_url =
                gateway.register_route(route_id.clone(), token.clone(), Arc::clone(&upstream));

            let resolved_config = McpServerConfig {
                id: server.id.clone(),
                name: server.name.clone(),
                scope: server.scope,
                workspace_id: server.workspace_id.clone(),
                enabled: server.enabled,
                updated_at_ms: server.updated_at_ms,
                transport: McpTransportConfig::Http {
                    url: endpoint_url.clone(),
                    headers: vec![McpKeyValueEntry {
                        name: "Authorization".to_string(),
                        value: format!("Bearer {token}"),
                    }],
                    launch: None,
                },
            };

            info!(
                server_id = server.id.as_str(),
                server_name = %server.name,
                url = %endpoint_url,
                "started shared Stdio-to-HTTP MCP proxy"
            );

            Ok(StartedInstance {
                resolved_config,
                endpoint_url,
                state_type: SharedMcpState::Running,
                detail: None,
                backend: RunningBackend::StdioProxy { route_id, upstream },
            })
        }
        McpTransportConfig::Http {
            url,
            headers,
            launch: Some(launch),
        } => {
            start_hosted_http_or_sse(
                &server,
                url,
                headers,
                launch,
                false,
                cwd,
                generation,
                internal_tx,
            )
            .await
        }
        McpTransportConfig::Sse {
            url,
            headers,
            launch: Some(launch),
        } => {
            start_hosted_http_or_sse(
                &server,
                url,
                headers,
                launch,
                true,
                cwd,
                generation,
                internal_tx,
            )
            .await
        }
        _ => Err("MCP server is not configured for shared/managed mode".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_hosted_http_or_sse(
    server: &McpServerConfig,
    raw_url: &str,
    headers: &[McpKeyValueEntry],
    launch: &McpManagedLaunch,
    is_sse: bool,
    cwd: Option<PathBuf>,
    generation: u64,
    internal_tx: mpsc::UnboundedSender<ActorInternalEvent>,
) -> Result<StartedInstance, String> {
    let uses_dynamic_port = raw_url.contains(PORT_PLACEHOLDER)
        || launch.args.iter().any(|arg| arg.contains(PORT_PLACEHOLDER));

    let (resolved_url, resolved_args) = if uses_dynamic_port {
        let port = allocate_loopback_port()
            .await
            .map_err(|err| format!("Failed allocating local port: {err}"))?;
        let port_str = port.to_string();

        (
            raw_url.replace(PORT_PLACEHOLDER, &port_str),
            launch
                .args
                .iter()
                .map(|arg| arg.replace(PORT_PLACEHOLDER, &port_str))
                .collect::<Vec<_>>(),
        )
    } else {
        (raw_url.to_string(), launch.args.clone())
    };

    let addr = extract_http_host_port(&resolved_url)
        .ok_or_else(|| format!("Could not resolve host:port from URL '{resolved_url}'"))?;

    // If a fixed port is already listening, reuse the existing external instance directly.
    if !uses_dynamic_port && is_tcp_reachable(&addr, EXTERNAL_PROBE_TIMEOUT).await {
        info!(
            server_id = server.id.as_str(),
            server_name = %server.name,
            url = %resolved_url,
            "reusing already-running external HTTP/SSE MCP server"
        );

        let resolved_config =
            build_resolved_http_config(server, resolved_url.clone(), headers, is_sse);

        return Ok(StartedInstance {
            resolved_config,
            endpoint_url: resolved_url,
            state_type: SharedMcpState::ExternalRunning,
            detail: None,
            backend: RunningBackend::ExternalReused,
        });
    }

    let (process, stdin, stdout) = spawn_mcp_process(
        &launch.command,
        resolved_args,
        &launch.env,
        cwd,
        "Managed HTTP MCP server requires a non-empty launch command",
    )
    .await
    .map_err(|err| err.to_string())?;

    // Drain stdout continuously so verbose HTTP MCP servers never hit SIGPIPE or full pipe buffers.
    let exit_tx = internal_tx.clone();
    let exit_sid = server.id.clone();
    let watch_proc = Arc::clone(&process);

    let stdout_task = tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        let mut buf = [0u8; 4096];

        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }

        // Wait briefly for exit status to settle; report exit only once try_exit_status confirms termination.
        for delay in [Duration::from_millis(50), Duration::from_millis(200)] {
            sleep(delay).await;

            if let Some(status) = watch_proc.try_exit_status() {
                let stderr = format_stderr_tail(&watch_proc.recent_stderr());
                let reason = append_stderr(
                    format!("Managed HTTP MCP process exited ({status})"),
                    stderr,
                );

                let _ = exit_tx.send(ActorInternalEvent::ProcessExited {
                    server_id: exit_sid,
                    generation,
                    reason,
                });

                return;
            }
        }
    });

    // Wait for TCP readiness while failing fast if the child exits early.
    let deadline = Instant::now() + DEFAULT_HOSTED_STARTUP_TIMEOUT;

    loop {
        if let Some(status) = process.try_exit_status() {
            let stderr = format_stderr_tail(&process.recent_stderr());
            stdout_task.abort();
            process.terminate(DEFAULT_TERMINATE_GRACE).await;

            return Err(append_stderr(
                format!("Process exited before listening on {addr} ({status})"),
                stderr,
            ));
        }

        if is_tcp_reachable(&addr, Duration::from_millis(250)).await {
            break;
        }

        if Instant::now() >= deadline {
            let stderr = format_stderr_tail(&process.recent_stderr());
            stdout_task.abort();
            process.terminate(DEFAULT_TERMINATE_GRACE).await;

            return Err(append_stderr(
                format!("Timed out waiting for MCP server to listen on {addr}"),
                stderr,
            ));
        }

        sleep(HOSTED_POLL_INTERVAL).await;
    }

    info!(
        server_id = server.id.as_str(),
        server_name = %server.name,
        url = %resolved_url,
        "started managed external HTTP/SSE MCP server"
    );

    let resolved_config = build_resolved_http_config(server, resolved_url.clone(), headers, is_sse);

    Ok(StartedInstance {
        resolved_config,
        endpoint_url: resolved_url,
        state_type: SharedMcpState::Running,
        detail: None,
        backend: RunningBackend::HostedProcess(HostedHttpInstance {
            process,
            _stdin: stdin,
            stdout_task,
        }),
    })
}

fn build_resolved_http_config(
    server: &McpServerConfig,
    url: String,
    headers: &[McpKeyValueEntry],
    is_sse: bool,
) -> McpServerConfig {
    let transport = if is_sse {
        McpTransportConfig::Sse {
            url,
            headers: headers.to_vec(),
            launch: None,
        }
    } else {
        McpTransportConfig::Http {
            url,
            headers: headers.to_vec(),
            launch: None,
        }
    };

    McpServerConfig {
        id: server.id.clone(),
        name: server.name.clone(),
        scope: server.scope,
        workspace_id: server.workspace_id.clone(),
        enabled: server.enabled,
        updated_at_ms: server.updated_at_ms,
        transport,
    }
}

async fn is_tcp_reachable(addr: &str, max_wait: Duration) -> bool {
    matches!(timeout(max_wait, TcpStream::connect(addr)).await, Ok(Ok(_)))
}

async fn allocate_loopback_port() -> io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

pub(super) fn resolve_effective_cwd(
    server: &McpServerConfig,
    cwd: Option<PathBuf>,
) -> Option<PathBuf> {
    match server.scope {
        McpServerScope::Workspace => cwd.or_else(resolve_home_dir),
        McpServerScope::Global => resolve_home_dir(),
    }
}

pub(super) async fn spawn_mcp_process(
    command: &str,
    args: Vec<String>,
    env_entries: &[McpKeyValueEntry],
    cwd: Option<PathBuf>,
    empty_command_error: &str,
) -> Result<(Arc<ManagedProcess>, ChildStdin, ChildStdout), ChatError> {
    let trimmed_cmd = command.trim();

    if trimmed_cmd.is_empty() {
        return Err(ChatError::invalid_request(empty_command_error));
    }

    let mut env = LoginShellEnv::resolve_async().await;

    for entry in env_entries {
        let name = entry.name.trim();
        if !name.is_empty() {
            set_env_key(&mut env, name.to_string(), entry.value.clone());
        }
    }

    let spec = ProcessLaunchSpec::prepare_cli(trimmed_cmd, args, env, cwd, Vec::new(), None);
    let (process, stdin, stdout) = ManagedProcess::spawn(&spec)?;
    Ok((Arc::new(process), stdin, stdout))
}

fn sanitize_route_id(server_id: &str) -> String {
    let cleaned = sanitize_ascii_ident(server_id, '-');

    if cleaned.is_empty() {
        "mcp".to_string()
    } else {
        cleaned
    }
}

pub(super) fn compute_shared_mcp_fingerprint(
    server: &McpServerConfig,
    cwd: Option<&PathBuf>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(server.id.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(server.name.as_bytes());
    hasher.update(b"\0");

    if let Some(dir) = cwd {
        hasher.update(dir.to_string_lossy().as_bytes());
    }

    hasher.update(b"\0");

    if let Ok(serialized) = serde_json::to_vec(&server.transport) {
        hasher.update(&serialized);
    }

    hex::encode(hasher.finalize())
}
