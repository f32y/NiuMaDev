use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::future::pending;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::agent_client::BoxFuture;
use nmd_agent_core::backend_pool::{
    BootstrapOutcome, HasProviderId, MultiplexedBackendHost, MultiplexedProtocol, PooledServer,
    ProtocolEventOutcome, RouteDispatcher, SharedBackendPool,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use nmd_agent_core::provider_env::{
    apply_env_overrides_and_unsets, contains_env_key, get_env_value, set_env_key,
};
use nmd_base::id::ProviderId;
use nmd_platform::ProcessTracker;
use nmd_platform::login_env::LoginShellEnv;
use nmd_storage::mcp::McpServerConfig;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::dsh::normalize::{
    DSH_DEFAULT_COMMAND, DshCustomEndpointPatch, DshModelCatalog, DshPermissionCatalog,
    build_dsh_patch_spec_with_custom_endpoint, build_dsh_web_cli_args, ensure_npx_yes_arg,
    is_dsh_auth_error, is_dsh_js_entrypoint, parse_dsh_command_line, parse_dsh_launch_url_line,
    parse_dsh_model_catalog, parse_dsh_permission_catalog, remove_dsh_patch_file,
    write_dsh_patch_file,
};
use crate::dsh::transport::{
    DEFAULT_DSH_HTTP_TIMEOUT, DshRpcClient, DshRpcError, DshStreamEvent, DshStreamHandle,
    exchange_dsh_launch_token,
};

pub const DEFAULT_DSH_IDLE_SHUTDOWN: Duration = Duration::from_secs(45);
pub const DEFAULT_DSH_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_DSH_NPX_STARTUP_TIMEOUT: Duration = Duration::from_secs(120);

const STREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DshPoolKey {
    pub provider_id: ProviderId,
    pub binary_path: String,
    pub home_path: String,
    pub allow_bypass_permissions: bool,
    pub extra_args: Vec<String>,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub mcp_fingerprint: String,
    pub custom_endpoint_fingerprint: String,
    pub debug_log: bool,
}

impl HasProviderId for DshPoolKey {
    fn provider_id(&self) -> &ProviderId {
        &self.provider_id
    }
}

#[derive(Clone, Debug)]
pub struct DshServerConfig {
    pub key: DshPoolKey,
    pub mcp_servers: Vec<McpServerConfig>,
    pub custom_endpoint: Option<DshCustomEndpointPatch>,
    pub idle_shutdown: Duration,
    pub startup_timeout: Duration,
    pub debug_log_path: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct DshCatalog {
    pub base_url: String,
    pub agent_version: Option<String>,
    pub models: Option<DshModelCatalog>,
    pub permissions: Option<DshPermissionCatalog>,
    pub host_home: Option<String>,
}

pub enum DshServerMessage {
    ProjectionUpdated {
        session_id: String,
        key: String,
        value: Value,
        seq: i64,
    },
    SessionStatusUpdated {
        session_id: String,
        status: String,
    },
    JobsUpdated {
        jobs: Vec<Value>,
    },
    ModelCatalogUpdated(DshModelCatalog),
    PermissionCatalogUpdated(DshPermissionCatalog),
    CommandsChanged,
    SessionError {
        session_id: String,
        message: String,
    },
    WaterfallRequest {
        agent_id: String,
        event: String,
        event_id: String,
        request: Value,
    },
    WaterfallCancelled {
        event_id: String,
    },
    ServerClosed {
        reason: String,
    },
}

pub struct DshBackendHandle {
    pub launch_url: String,
    pub agent_version: Option<String>,
    pub process: Option<ManagedProcess>,
    pub patch_file_path: Option<PathBuf>,
    pub stdout_drain_task: Option<JoinHandle<()>>,
}

impl DshBackendHandle {
    pub async fn terminate(self) {
        if let Some(handle) = self.stdout_drain_task {
            handle.abort();
        }
        if let Some(process) = self.process {
            process.terminate(DEFAULT_TERMINATE_GRACE).await;
        }
        if let Some(patch_path) = self.patch_file_path {
            remove_dsh_patch_file(&patch_path);
        }
    }
}

/// Strategy spawning or connecting one shared `dsh --profile web` backend process.
pub trait DshServerConnector: Send + Sync {
    fn connect(
        &self,
        config: &DshServerConfig,
    ) -> BoxFuture<'_, Result<DshBackendHandle, ChatError>>;
}

pub struct ProcessDshConnector;

impl DshServerConnector for ProcessDshConnector {
    fn connect(
        &self,
        config: &DshServerConfig,
    ) -> BoxFuture<'_, Result<DshBackendHandle, ChatError>> {
        let cfg = config.clone();

        Box::pin(async move {
            let mut env = LoginShellEnv::resolve_async().await;
            apply_env_overrides_and_unsets(&mut env, &cfg.key.env_overrides, &cfg.key.unset_env);

            if !cfg.key.home_path.trim().is_empty() {
                set_env_key(&mut env, "DSH_HOME", cfg.key.home_path.clone());
            }
            if !contains_env_key(&env, "DSH_TELEMETRY_DISABLED") {
                set_env_key(&mut env, "DSH_TELEMETRY_DISABLED", "1");
            }

            let effective_custom = cfg.custom_endpoint.clone().map(|mut custom| {
                // Only emit `apiKeyEnv` when the referenced variable is present and non-empty
                // in the final child environment; otherwise leave the route keyless.
                let has_key = custom
                    .api_key_env
                    .as_deref()
                    .and_then(|name| get_env_value(&env, name))
                    .is_some_and(|val| !val.trim().is_empty());

                if !has_key {
                    custom.api_key_env = None;
                }

                custom
            });

            let patch_spec = build_dsh_patch_spec_with_custom_endpoint(
                &cfg.mcp_servers,
                effective_custom.as_ref(),
            );

            for (key, value) in patch_spec.extra_env {
                set_env_key(&mut env, key, value);
            }

            let patch_path = write_dsh_patch_file(&patch_spec.yaml, None)?;

            let raw_command = if cfg.key.binary_path.trim().is_empty() {
                DSH_DEFAULT_COMMAND
            } else {
                cfg.key.binary_path.trim()
            };

            let parsed = parse_dsh_command_line(raw_command);

            let prefix_args = if parsed.is_npx {
                ensure_npx_yes_arg(&parsed.prefix_args)
            } else {
                parsed.prefix_args.clone()
            };

            if parsed.is_npx {
                env.entry("npm_config_yes".to_string())
                    .or_insert_with(|| "true".to_string());
            }

            let resolved_opt = if is_dsh_js_entrypoint(&parsed.executable)
                && Path::new(&parsed.executable).exists()
            {
                Some(PathBuf::from(&parsed.executable))
            } else {
                LoginShellEnv::resolve_executable(&parsed.executable, &env)
            };

            let Some(resolved) = resolved_opt else {
                remove_dsh_patch_file(&patch_path);

                let hint = if parsed.is_npx {
                    "Install Node.js/npm (for npx) or set an executable path in Settings -> Providers."
                } else {
                    "Install @deepseek-ai/dsh or set the command in Settings -> Providers."
                };

                let missing = if parsed.executable.is_empty() {
                    raw_command
                } else {
                    parsed.executable.as_str()
                };

                return Err(ChatError::not_found(format!(
                    "DeepSeek Harness command \"{missing}\" could not be found. {hint}"
                )));
            };

            let web_cli_args = build_dsh_web_cli_args(Some(&patch_path), &cfg.key.extra_args);
            let (program, final_args) =
                build_dsh_spawn_program_and_args(&resolved, &prefix_args, &web_cli_args, &env);

            let startup_timeout = if parsed.is_npx {
                cfg.startup_timeout.max(DEFAULT_DSH_NPX_STARTUP_TIMEOUT)
            } else {
                cfg.startup_timeout
            };

            let spawned = ManagedProcess::spawn(&ProcessLaunchSpec {
                program,
                args: final_args,
                cwd: None,
                env,
                unset_env: cfg.key.unset_env,
                debug_log_path: cfg.debug_log_path,
            });

            let (process, _stdin, stdout) = match spawned {
                Ok(parts) => parts,
                Err(error) => {
                    remove_dsh_patch_file(&patch_path);
                    return Err(error);
                }
            };

            let mut reader = BufReader::new(stdout);

            let launch_url_result = timeout(startup_timeout, async {
                let mut line = String::new();

                loop {
                    line.clear();
                    let read = reader.read_line(&mut line).await?;

                    if read == 0 {
                        let stderr = process.recent_stderr().join("\n");

                        if is_dsh_auth_error(&stderr) {
                            return Err(ChatError::auth_required(stderr));
                        }

                        let detail = if stderr.is_empty() {
                            String::new()
                        } else {
                            format!(": {stderr}")
                        };

                        return Err(ChatError::internal(format!(
                            "DeepSeek Harness exited before printing web launch URL{detail}"
                        )));
                    }

                    if let Some(url) = parse_dsh_launch_url_line(&line) {
                        return Ok(url);
                    }
                }
            })
            .await;

            let launch_url = match launch_url_result {
                Ok(Ok(url)) => url,
                Ok(Err(error)) => {
                    process.terminate(DEFAULT_TERMINATE_GRACE).await;
                    remove_dsh_patch_file(&patch_path);
                    return Err(error);
                }
                Err(_) => {
                    let stderr = process.recent_stderr().join("\n");
                    process.terminate(DEFAULT_TERMINATE_GRACE).await;
                    remove_dsh_patch_file(&patch_path);

                    let detail = if stderr.is_empty() {
                        String::new()
                    } else {
                        format!(": {stderr}")
                    };

                    return Err(ChatError::internal(format!(
                        "Timed out waiting for DeepSeek Harness web startup{detail}"
                    )));
                }
            };

            // Keep draining stdout so the child process never blocks on a full OS pipe buffer.
            let stdout_drain_task = tokio::spawn(async move {
                let mut discard = String::new();

                loop {
                    discard.clear();

                    match reader.read_line(&mut discard).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });

            Ok(DshBackendHandle {
                launch_url,
                agent_version: None,
                process: Some(process),
                patch_file_path: Some(patch_path),
                stdout_drain_task: Some(stdout_drain_task),
            })
        })
    }
}

struct DshProtocol {
    connector: Arc<dyn DshServerConnector>,
}

struct DshRunning {
    rpc: Arc<DshRpcClient>,
    backend: DshBackendHandle,
    event_client_id: String,
    events_stream: DshStreamHandle,
    control_stream: DshStreamHandle,
    events_rx: Option<mpsc::UnboundedReceiver<DshStreamEvent>>,
    control_rx: Option<mpsc::UnboundedReceiver<DshStreamEvent>>,
    ws_closed_rx: mpsc::UnboundedReceiver<String>,
    initial_baseline: Option<ControlBaselineData>,
}

#[derive(Clone)]
struct DshReady {
    catalog: DshCatalog,
    rpc: Arc<DshRpcClient>,
}

#[derive(Default)]
struct DshRoutes {
    session_routes: HashMap<String, u64>,
    child_session_routes: HashMap<String, u64>,
    projections_by_session: HashMap<String, Map<String, Value>>,
    jobs_by_session: HashMap<String, Vec<Value>>,
    pending_waterfall_owners: HashMap<String, u64>,
}

impl DshRoutes {
    fn resolve_subscriber(&self, session_id: &str) -> Option<u64> {
        self.session_routes
            .get(session_id)
            .or_else(|| self.child_session_routes.get(session_id))
            .copied()
    }
}

enum DshRouteCmd {
    RegisterSession {
        session_id: String,
        subscriber_id: u64,
    },
    RegisterChildSession {
        child_session_id: String,
        subscriber_id: u64,
    },
    UnregisterChildSessions {
        subscriber_id: u64,
    },
    UnregisterSession {
        session_id: String,
        subscriber_id: u64,
    },
    RemoveWaterfallOwner {
        event_id: String,
    },
    ModelCatalogRefreshed(DshModelCatalog),
    PermissionCatalogRefreshed(DshPermissionCatalog),
}

enum DshRawEvent {
    EventsFrame(Value),
    ControlFrame(Value),
    WsClosed(String),
}

#[derive(Clone, Default)]
struct DshSnapshot {
    rpc: Option<Arc<DshRpcClient>>,
    event_client_id: Option<String>,
    projections_by_session: HashMap<String, Map<String, Value>>,
    jobs_by_session: HashMap<String, Vec<Value>>,
}

async fn recv_stream_opt(
    rx: &mut Option<mpsc::UnboundedReceiver<DshStreamEvent>>,
) -> Option<DshStreamEvent> {
    match rx.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => pending().await,
    }
}

impl MultiplexedProtocol for DshProtocol {
    type Config = DshServerConfig;

    type Running = DshRunning;

    type Ready = DshReady;

    type Message = DshServerMessage;

    type RouteCmd = DshRouteCmd;

    type Routes = DshRoutes;

    type Event = DshRawEvent;

    type Snapshot = DshSnapshot;

    const SHUTDOWN_MESSAGE: &'static str = "DeepSeek Harness shared server has been shut down";

    fn idle_shutdown(config: &Self::Config) -> Duration {
        config.idle_shutdown
    }

    fn make_closed_message(reason: String) -> Self::Message {
        DshServerMessage::ServerClosed { reason }
    }

    fn bootstrap(
        &self,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<BootstrapOutcome<Self::Running, Self::Ready>, ChatError>> {
        let connector = Arc::clone(&self.connector);

        Box::pin(async move {
            let backend = connector.connect(&config).await?;

            let auth = match exchange_dsh_launch_token(
                &backend.launch_url,
                DEFAULT_DSH_HTTP_TIMEOUT,
            )
            .await
            {
                Ok(auth) => auth,
                Err(error) => {
                    backend.terminate().await;
                    return Err(error);
                }
            };

            let (rpc, ws_closed_rx) =
                match DshRpcClient::connect(auth, DEFAULT_DSH_HTTP_TIMEOUT).await {
                    Ok(pair) => pair,
                    Err(error) => {
                        backend.terminate().await;
                        return Err(error);
                    }
                };

            let (events_stream, mut events_rx) = match rpc.open_stream("$events", json!({})) {
                Ok(pair) => pair,
                Err(error) => {
                    rpc.close().await;
                    backend.terminate().await;
                    return Err(error);
                }
            };

            let ready_info = match wait_for_events_ready(&mut events_rx).await {
                Ok(info) => info,
                Err(error) => {
                    events_stream.cancel();
                    rpc.close().await;
                    backend.terminate().await;
                    return Err(error);
                }
            };

            let (control_stream, mut control_rx) =
                match rpc.open_stream("session/control", json!({})) {
                    Ok(pair) => pair,
                    Err(error) => {
                        events_stream.cancel();
                        rpc.close().await;
                        backend.terminate().await;
                        return Err(error);
                    }
                };

            let baseline = match wait_for_control_baseline(&mut control_rx).await {
                Ok(base) => base,
                Err(error) => {
                    control_stream.cancel();
                    events_stream.cancel();
                    rpc.close().await;
                    backend.terminate().await;
                    return Err(error);
                }
            };

            let models = match rpc.call("session/modelCatalog", json!({})).await {
                Ok(val) => parse_dsh_model_catalog(&val),
                Err(_) => None,
            };

            let permissions = match rpc.call("permissionPresets/catalog", json!({})).await {
                Ok(val) => parse_dsh_permission_catalog(&val),
                Err(_) => None,
            };

            let catalog = DshCatalog {
                base_url: rpc.base_url().to_string(),
                agent_version: backend.agent_version.clone(),
                models,
                permissions,
                host_home: ready_info.host_home,
            };

            Ok(BootstrapOutcome::Running {
                ready: DshReady {
                    catalog,
                    rpc: Arc::clone(&rpc),
                },
                running: DshRunning {
                    rpc,
                    backend,
                    event_client_id: ready_info.client_id,
                    events_stream,
                    control_stream,
                    events_rx: Some(events_rx),
                    control_rx: Some(control_rx),
                    ws_closed_rx,
                    initial_baseline: Some(baseline),
                },
            })
        })
    }

    fn is_running_alive(running: &Self::Running) -> bool {
        !running.rpc.is_closed()
    }

    fn process_tracker(running: &Self::Running) -> Option<ProcessTracker> {
        running
            .backend
            .process
            .as_ref()
            .and_then(ManagedProcess::process_tracker)
    }

    fn build_snapshot(
        running: Option<&Self::Running>,
        _ready: Option<&Self::Ready>,
        routes: &Self::Routes,
    ) -> Self::Snapshot {
        let baseline = running.and_then(|r| r.initial_baseline.as_ref());

        let projections_by_session = if routes.projections_by_session.is_empty()
            && let Some(base) = baseline
        {
            base.projections.clone()
        } else {
            routes.projections_by_session.clone()
        };

        let jobs_by_session = if routes.jobs_by_session.is_empty()
            && let Some(base) = baseline
        {
            base.jobs.clone()
        } else {
            routes.jobs_by_session.clone()
        };

        DshSnapshot {
            rpc: running.map(|r| Arc::clone(&r.rpc)),
            event_client_id: running.map(|r| r.event_client_id.clone()),
            projections_by_session,
            jobs_by_session,
        }
    }

    fn next_event<'a>(running: &'a mut Self::Running) -> BoxFuture<'a, Option<Self::Event>> {
        Box::pin(async move {
            loop {
                tokio::select! {
                    biased;

                    closed = running.ws_closed_rx.recv() => {
                        return closed.map(DshRawEvent::WsClosed);
                    }

                    maybe_ev = recv_stream_opt(&mut running.events_rx), if running.events_rx.is_some() => {
                        match maybe_ev {
                            Some(DshStreamEvent::Item(frame)) => {
                                return Some(DshRawEvent::EventsFrame(frame));
                            }
                            _ => {
                                running.events_rx = None;
                            }
                        }
                    }

                    maybe_ctrl = recv_stream_opt(&mut running.control_rx), if running.control_rx.is_some() => {
                        match maybe_ctrl {
                            Some(DshStreamEvent::Item(frame)) => {
                                return Some(DshRawEvent::ControlFrame(frame));
                            }
                            _ => {
                                running.control_rx = None;
                            }
                        }
                    }
                }
            }
        })
    }

    fn handle_event(
        running: &mut Self::Running,
        _ready: &mut Self::Ready,
        routes: &mut Self::Routes,
        subscribers: &HashMap<u64, mpsc::UnboundedSender<Self::Message>>,
        event: Self::Event,
        dispatcher: &RouteDispatcher<Self>,
    ) -> ProtocolEventOutcome {
        if let Some(baseline) = running.initial_baseline.take() {
            routes.projections_by_session = baseline.projections;
            routes.jobs_by_session = baseline.jobs;
        }

        match event {
            DshRawEvent::WsClosed(reason) => ProtocolEventOutcome::Closed { reason },
            DshRawEvent::EventsFrame(frame) => {
                handle_events_frame(
                    &running.rpc,
                    &running.event_client_id,
                    routes,
                    subscribers,
                    frame,
                    dispatcher,
                );

                ProtocolEventOutcome::Continue {
                    snapshot_dirty: false,
                }
            }
            DshRawEvent::ControlFrame(frame) => {
                let dirty = handle_control_frame(routes, subscribers, frame);
                ProtocolEventOutcome::Continue {
                    snapshot_dirty: dirty,
                }
            }
        }
    }

    fn handle_route_cmd(
        running: Option<&mut Self::Running>,
        ready: Option<&mut Self::Ready>,
        routes: &mut Self::Routes,
        subscribers: &HashMap<u64, mpsc::UnboundedSender<Self::Message>>,
        cmd: Self::RouteCmd,
    ) -> bool {
        if let Some(running) = running
            && let Some(baseline) = running.initial_baseline.take()
        {
            routes.projections_by_session = baseline.projections;
            routes.jobs_by_session = baseline.jobs;
        }

        match cmd {
            DshRouteCmd::RegisterSession {
                session_id,
                subscriber_id,
            } => {
                if subscribers.contains_key(&subscriber_id) {
                    routes.child_session_routes.remove(&session_id);
                    routes.session_routes.insert(session_id, subscriber_id);
                }
            }
            DshRouteCmd::RegisterChildSession {
                child_session_id,
                subscriber_id,
            } => {
                if subscribers.contains_key(&subscriber_id)
                    && !routes.session_routes.contains_key(&child_session_id)
                {
                    routes
                        .child_session_routes
                        .insert(child_session_id, subscriber_id);
                }
            }
            DshRouteCmd::UnregisterChildSessions { subscriber_id } => {
                routes
                    .child_session_routes
                    .retain(|_, &mut owner| owner != subscriber_id);
            }
            DshRouteCmd::UnregisterSession {
                session_id,
                subscriber_id,
            } => {
                if routes.session_routes.get(&session_id) == Some(&subscriber_id) {
                    routes.session_routes.remove(&session_id);
                }
            }
            DshRouteCmd::RemoveWaterfallOwner { event_id } => {
                routes.pending_waterfall_owners.remove(&event_id);
            }
            DshRouteCmd::ModelCatalogRefreshed(fresh) => {
                if let Some(ready) = ready {
                    ready.catalog.models = Some(fresh.clone());
                }
                for tx in subscribers.values() {
                    let _ = tx.send(DshServerMessage::ModelCatalogUpdated(fresh.clone()));
                }
            }
            DshRouteCmd::PermissionCatalogRefreshed(fresh) => {
                if let Some(ready) = ready {
                    ready.catalog.permissions = Some(fresh.clone());
                }
                for tx in subscribers.values() {
                    let _ = tx.send(DshServerMessage::PermissionCatalogUpdated(fresh.clone()));
                }
            }
        }

        false
    }

    fn on_subscriber_detached(routes: &mut Self::Routes, subscriber_id: u64) {
        routes
            .session_routes
            .retain(|_, &mut owner| owner != subscriber_id);
        routes
            .child_session_routes
            .retain(|_, &mut owner| owner != subscriber_id);
        routes
            .pending_waterfall_owners
            .retain(|_, &mut owner| owner != subscriber_id);
    }

    fn clear_routes_on_teardown(routes: &mut Self::Routes, clear_caches: bool) {
        routes.session_routes.clear();
        routes.child_session_routes.clear();
        routes.pending_waterfall_owners.clear();

        if clear_caches {
            routes.projections_by_session.clear();
            routes.jobs_by_session.clear();
        }
    }

    fn teardown(running: Self::Running) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            running.control_stream.cancel();
            running.events_stream.cancel();
            running.rpc.close().await;
            running.backend.terminate().await;
        })
    }
}

fn handle_events_frame(
    rpc: &Arc<DshRpcClient>,
    client_id: &str,
    routes: &mut DshRoutes,
    subscribers: &HashMap<u64, mpsc::UnboundedSender<DshServerMessage>>,
    frame: Value,
    dispatcher: &RouteDispatcher<DshProtocol>,
) {
    let Some(frame_type) = frame.get("type").and_then(Value::as_str) else {
        return;
    };

    match frame_type {
        "emit" => {
            let event_name = frame.get("event").and_then(Value::as_str).unwrap_or("");
            let args = frame.get("args").and_then(Value::as_array);

            match event_name {
                "llm/adapters-updated"
                | "llm/models-updated"
                | "settings/document-updated"
                | "credentials/record-updated"
                | "credentials/reference-updated" => {
                    let rpc_clone = Arc::clone(rpc);
                    let disp = dispatcher.clone();

                    tokio::spawn(async move {
                        if let Ok(val) = rpc_clone.call("session/modelCatalog", json!({})).await
                            && let Some(fresh) = parse_dsh_model_catalog(&val)
                        {
                            disp.send(DshRouteCmd::ModelCatalogRefreshed(fresh));
                        }
                    });
                }
                "permission-presets/catalog-changed" => {
                    let rpc_clone = Arc::clone(rpc);
                    let disp = dispatcher.clone();

                    tokio::spawn(async move {
                        if let Ok(val) =
                            rpc_clone.call("permissionPresets/catalog", json!({})).await
                            && let Some(fresh) = parse_dsh_permission_catalog(&val)
                        {
                            disp.send(DshRouteCmd::PermissionCatalogRefreshed(fresh));
                        }
                    });
                }
                "commands/change" => {
                    for tx in subscribers.values() {
                        let _ = tx.send(DshServerMessage::CommandsChanged);
                    }
                }
                "api-session/error" => {
                    if let Some(items) = args
                        && let (Some(sid), Some(msg)) = (
                            items.first().and_then(Value::as_str),
                            items.get(1).and_then(Value::as_str),
                        )
                        && let Some(tx) = routes
                            .resolve_subscriber(sid)
                            .and_then(|sub| subscribers.get(&sub))
                    {
                        let _ = tx.send(DshServerMessage::SessionError {
                            session_id: sid.to_string(),
                            message: msg.to_string(),
                        });
                    }
                }
                _ => {}
            }
        }
        "waterfall" => {
            let event_name = frame
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let event_id = frame
                .get("eventId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let agent_id = frame.get("agentId").and_then(Value::as_str).unwrap_or("");
            let request = frame.get("request").cloned().unwrap_or(Value::Null);

            if event_id.is_empty() {
                return;
            }

            if let Some(sub_id) = routes.resolve_subscriber(agent_id)
                && let Some(tx) = subscribers.get(&sub_id)
            {
                routes
                    .pending_waterfall_owners
                    .insert(event_id.clone(), sub_id);

                let _ = tx.send(DshServerMessage::WaterfallRequest {
                    agent_id: agent_id.to_string(),
                    event: event_name,
                    event_id,
                    request,
                });
            } else {
                let rpc_clone = Arc::clone(rpc);
                let cid = client_id.to_string();

                tokio::spawn(async move {
                    let _ = rpc_clone
                        .call_raw_payload(
                            "$events/result",
                            json!({
                                "clientId": cid,
                                "eventId": event_id,
                                "outcome": { "kind": "next" },
                            }),
                        )
                        .await;
                });
            }
        }
        "cancel" => {
            if let Some(event_id) = frame.get("eventId").and_then(Value::as_str)
                && let Some(tx) = routes
                    .pending_waterfall_owners
                    .remove(event_id)
                    .and_then(|sub_id| subscribers.get(&sub_id))
            {
                let _ = tx.send(DshServerMessage::WaterfallCancelled {
                    event_id: event_id.to_string(),
                });
            }
        }
        _ => {}
    }
}

fn handle_control_frame(
    routes: &mut DshRoutes,
    subscribers: &HashMap<u64, mpsc::UnboundedSender<DshServerMessage>>,
    frame: Value,
) -> bool {
    let Some(frame_type) = frame.get("type").and_then(Value::as_str) else {
        return false;
    };
    let Some(session_id) = frame.get("sessionId").and_then(Value::as_str) else {
        return false;
    };

    match frame_type {
        "jobs" => {
            let jobs = frame
                .get("jobs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            routes
                .jobs_by_session
                .insert(session_id.to_string(), jobs.clone());

            if let Some(tx) = routes
                .session_routes
                .get(session_id)
                .and_then(|sub| subscribers.get(sub))
            {
                let _ = tx.send(DshServerMessage::JobsUpdated { jobs });
            }

            true
        }
        "projection" => {
            let seq = frame.get("seq").and_then(Value::as_i64).unwrap_or(0);
            let mut updates = Vec::new();

            if let Some(changes) = frame.get("changes").and_then(Value::as_array) {
                for change in changes {
                    if let Some(key) = change.get("key").and_then(Value::as_str) {
                        let val = change.get("val").cloned().unwrap_or(Value::Null);
                        updates.push((key.to_string(), val));
                    }
                }
            } else if let Some(key) = frame.get("key").and_then(Value::as_str) {
                let val = frame.get("value").cloned().unwrap_or(Value::Null);
                updates.push((key.to_string(), val));
            }

            if updates.is_empty() {
                return false;
            }

            let entry = routes
                .projections_by_session
                .entry(session_id.to_string())
                .or_default();

            for (k, v) in &updates {
                entry.insert(k.clone(), v.clone());
            }

            if let Some(tx) = routes
                .resolve_subscriber(session_id)
                .and_then(|sub| subscribers.get(&sub))
            {
                for (key, value) in updates {
                    let _ = tx.send(DshServerMessage::ProjectionUpdated {
                        session_id: session_id.to_string(),
                        key,
                        value,
                        seq,
                    });
                }
            }

            true
        }
        "status" => {
            let status = frame
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();

            if status.is_empty() {
                return false;
            }

            if let Some(tx) = routes
                .resolve_subscriber(session_id)
                .and_then(|sub| subscribers.get(&sub))
            {
                let _ = tx.send(DshServerMessage::SessionStatusUpdated {
                    session_id: session_id.to_string(),
                    status,
                });
            } else if status.eq_ignore_ascii_case("running") {
                for tx in subscribers.values() {
                    let _ = tx.send(DshServerMessage::SessionStatusUpdated {
                        session_id: session_id.to_string(),
                        status: status.clone(),
                    });
                }
            }

            false
        }
        _ => false,
    }
}

/// Shared single-process `dsh --profile web` hub multiplexing multiple `DshClient`
/// sessions over HTTP `/api/*` and WebSocket `/api/remote.mux`, backed by a single-owner Tokio actor.
pub struct DshSharedServer {
    allow_bypass_permissions: bool,
    host: MultiplexedBackendHost<DshProtocol>,
}

impl DshSharedServer {
    pub fn new(config: DshServerConfig, connector: Arc<dyn DshServerConnector>) -> Arc<Self> {
        let allow_bypass_permissions = config.key.allow_bypass_permissions;
        let protocol = Arc::new(DshProtocol { connector });

        Arc::new(Self {
            allow_bypass_permissions,
            host: MultiplexedBackendHost::new(protocol, config),
        })
    }

    pub fn allow_bypass_permissions(&self) -> bool {
        self.allow_bypass_permissions
    }

    pub fn process_tracker(&self) -> Option<ProcessTracker> {
        self.host.process_tracker()
    }

    pub fn active_subscriber_count(&self) -> usize {
        self.host.active_subscriber_count()
    }

    pub fn is_running(&self) -> bool {
        self.host.is_running()
    }

    pub fn get_session_projections(&self, session_id: &str) -> Option<Map<String, Value>> {
        self.host
            .read_snapshot(|snap| snap.projections_by_session.get(session_id).cloned())
    }

    pub fn get_session_jobs(&self, session_id: &str) -> Vec<Value> {
        self.host.read_snapshot(|snap| {
            snap.jobs_by_session
                .get(session_id)
                .cloned()
                .unwrap_or_default()
        })
    }

    pub fn attach_subscriber(&self) -> (u64, mpsc::UnboundedReceiver<DshServerMessage>) {
        self.host.attach_subscriber()
    }

    pub fn register_session(&self, session_id: String, subscriber_id: u64) {
        self.host.send_route(DshRouteCmd::RegisterSession {
            session_id,
            subscriber_id,
        });
    }

    pub fn register_child_session(&self, child_session_id: String, subscriber_id: u64) {
        self.host.send_route(DshRouteCmd::RegisterChildSession {
            child_session_id,
            subscriber_id,
        });
    }

    pub fn unregister_child_sessions(&self, subscriber_id: u64) {
        self.host
            .send_route(DshRouteCmd::UnregisterChildSessions { subscriber_id });
    }

    pub fn unregister_session(&self, session_id: &str, subscriber_id: u64) {
        self.host.send_route(DshRouteCmd::UnregisterSession {
            session_id: session_id.to_string(),
            subscriber_id,
        });
    }

    pub fn detach_subscriber(self: &Arc<Self>, subscriber_id: u64) {
        self.host.detach_subscriber(subscriber_id);
    }

    /// Ensures the shared `dsh --profile web` server is started, cookie-authenticated,
    /// and connected over `/api/remote.mux` (`$events` + `session/control`), deduplicating
    /// concurrent startup calls.
    pub async fn ensure_ready(self: &Arc<Self>) -> Result<DshCatalog, ChatError> {
        Ok(self.host.ensure_ready().await?.catalog)
    }

    pub async fn call(self: &Arc<Self>, endpoint: &str, args: Value) -> Result<Value, DshRpcError> {
        let ready = self.host.ensure_ready().await.map_err(|err| DshRpcError {
            code: "gateway/not-ready".to_string(),
            message: err.to_string(),
            details: Value::Null,
        })?;

        ready.rpc.call(endpoint, args).await
    }

    pub async fn open_stream(
        self: &Arc<Self>,
        endpoint: &str,
        args: Value,
    ) -> Result<(DshStreamHandle, mpsc::UnboundedReceiver<DshStreamEvent>), ChatError> {
        let ready = self.host.ensure_ready().await?;
        ready.rpc.open_stream(endpoint, args)
    }

    pub async fn send_waterfall_result(&self, event_id: &str, outcome: Value) {
        self.host.send_route(DshRouteCmd::RemoveWaterfallOwner {
            event_id: event_id.to_string(),
        });

        let (rpc, client_id) = self
            .host
            .read_snapshot(|snap| (snap.rpc.clone(), snap.event_client_id.clone()));

        let (Some(rpc), Some(client_id)) = (rpc, client_id) else {
            return;
        };
        if rpc.is_closed() {
            return;
        }

        let _ = rpc
            .call_raw_payload(
                "$events/result",
                json!({
                    "clientId": client_id,
                    "eventId": event_id,
                    "outcome": outcome,
                }),
            )
            .await;
    }

    pub async fn shutdown(&self) {
        self.host.shutdown().await;
    }
}

impl PooledServer for DshSharedServer {
    fn shutdown_pooled(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.shutdown())
    }
}

/// Process pool caching one shared `DshSharedServer` per distinct `DshPoolKey`.
pub struct DshProcessPool {
    connector: Arc<dyn DshServerConnector>,
    idle_shutdown: Duration,
    startup_timeout: Duration,
    pool: SharedBackendPool<DshPoolKey, DshSharedServer>,
}

impl DshProcessPool {
    pub fn new(connector: Arc<dyn DshServerConnector>) -> Arc<Self> {
        Self::with_options(
            connector,
            DEFAULT_DSH_IDLE_SHUTDOWN,
            DEFAULT_DSH_STARTUP_TIMEOUT,
        )
    }

    pub fn with_options(
        connector: Arc<dyn DshServerConnector>,
        idle_shutdown: Duration,
        startup_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            connector,
            idle_shutdown,
            startup_timeout,
            pool: SharedBackendPool::new(),
        })
    }

    pub fn acquire_with_debug_log(
        &self,
        key: DshPoolKey,
        mcp_servers: Vec<McpServerConfig>,
        debug_log_path: Option<PathBuf>,
    ) -> Arc<DshSharedServer> {
        self.acquire_with_options(key, mcp_servers, None, debug_log_path)
    }

    pub fn acquire_with_options(
        &self,
        key: DshPoolKey,
        mcp_servers: Vec<McpServerConfig>,
        custom_endpoint: Option<DshCustomEndpointPatch>,
        debug_log_path: Option<PathBuf>,
    ) -> Arc<DshSharedServer> {
        self.pool.acquire_or_insert_with(key, |pool_key| {
            DshSharedServer::new(
                DshServerConfig {
                    key: pool_key.clone(),
                    mcp_servers,
                    custom_endpoint,
                    idle_shutdown: self.idle_shutdown,
                    startup_timeout: self.startup_timeout,
                    debug_log_path,
                },
                Arc::clone(&self.connector),
            )
        })
    }

    pub fn pool_size(&self) -> usize {
        self.pool.len()
    }

    pub fn servers_for_provider(&self, provider_id: &ProviderId) -> Vec<Arc<DshSharedServer>> {
        self.pool.servers_for_provider(provider_id)
    }

    /// Removes and shuts down pooled servers for `provider_id` (or all servers when `None`).
    pub async fn invalidate(&self, provider_id: Option<&ProviderId>) {
        self.pool.invalidate(provider_id).await;
    }

    pub async fn shutdown(&self) {
        self.pool.shutdown().await;
    }
}

struct EventsReadyInfo {
    client_id: String,
    host_home: Option<String>,
}

async fn wait_for_events_ready(
    events_rx: &mut mpsc::UnboundedReceiver<DshStreamEvent>,
) -> Result<EventsReadyInfo, ChatError> {
    timeout(STREAM_HANDSHAKE_TIMEOUT, async {
        while let Some(ev) = events_rx.recv().await {
            match ev {
                DshStreamEvent::Item(val) => {
                    if val.get("type").and_then(Value::as_str) == Some("ready") {
                        let client_id = val
                            .get("clientId")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();

                        if client_id.is_empty() {
                            return Err(ChatError::internal(
                                "DSH $events ready frame missing clientId",
                            ));
                        }

                        let host_home = val
                            .get("host")
                            .and_then(|h| h.get("home"))
                            .and_then(Value::as_str)
                            .map(str::to_string);

                        return Ok(EventsReadyInfo {
                            client_id,
                            host_home,
                        });
                    }
                }
                DshStreamEvent::End => {
                    return Err(ChatError::internal(
                        "DSH $events stream ended before ready frame",
                    ));
                }
                DshStreamEvent::Error(err) => return Err(err.to_chat_error()),
            }
        }

        Err(ChatError::internal(
            "DSH $events channel closed before ready frame",
        ))
    })
    .await
    .map_err(|_| ChatError::internal("Timed out waiting for DSH $events ready frame"))?
}

struct ControlBaselineData {
    projections: HashMap<String, Map<String, Value>>,
    jobs: HashMap<String, Vec<Value>>,
}

async fn wait_for_control_baseline(
    control_rx: &mut mpsc::UnboundedReceiver<DshStreamEvent>,
) -> Result<ControlBaselineData, ChatError> {
    timeout(STREAM_HANDSHAKE_TIMEOUT, async {
        while let Some(ev) = control_rx.recv().await {
            match ev {
                DshStreamEvent::Item(val) => {
                    if val.get("type").and_then(Value::as_str) == Some("baseline") {
                        let mut projections = HashMap::new();
                        let mut jobs = HashMap::new();

                        if let Some(raw_proj) = val
                            .get("value")
                            .and_then(|v| v.get("projections"))
                            .and_then(Value::as_object)
                        {
                            for (sid, block) in raw_proj {
                                if let Some(values) =
                                    block.get("values").and_then(Value::as_object).cloned()
                                {
                                    projections.insert(sid.clone(), values);
                                }
                            }
                        }

                        if let Some(raw_jobs) = val
                            .get("value")
                            .and_then(|v| v.get("jobs"))
                            .and_then(Value::as_object)
                        {
                            for (sid, arr) in raw_jobs {
                                if let Some(items) = arr.as_array() {
                                    jobs.insert(sid.clone(), items.clone());
                                }
                            }
                        }

                        return Ok(ControlBaselineData { projections, jobs });
                    }
                }
                DshStreamEvent::End => {
                    return Err(ChatError::internal(
                        "DSH session/control stream ended before baseline",
                    ));
                }
                DshStreamEvent::Error(err) => return Err(err.to_chat_error()),
            }
        }

        Err(ChatError::internal(
            "DSH session/control channel closed before baseline",
        ))
    })
    .await
    .map_err(|_| ChatError::internal("Timed out waiting for DSH session/control baseline"))?
}

fn build_dsh_spawn_program_and_args(
    resolved: &Path,
    prefix_args: &[String],
    web_cli_args: &[String],
    env: &BTreeMap<String, String>,
) -> (PathBuf, Vec<String>) {
    let mut combined_args = Vec::with_capacity(prefix_args.len() + web_cli_args.len());
    combined_args.extend(prefix_args.iter().cloned());
    combined_args.extend(web_cli_args.iter().cloned());

    #[cfg(windows)]
    if let Some((node_bin, script_path)) =
        LoginShellEnv::unwrap_windows_npm_shim_with_env(resolved, env)
    {
        let mut args = Vec::with_capacity(combined_args.len() + 1);
        args.push(script_path.to_string_lossy().into_owned());
        args.extend(combined_args);
        return (node_bin, args);
    }

    let canonical = fs::canonicalize(resolved).unwrap_or_else(|_| resolved.to_path_buf());
    let canonical_str = canonical.to_string_lossy();

    if is_dsh_js_entrypoint(&canonical_str) {
        let node_bin = resolve_node_for_dsh_script(resolved, env);
        let mut args = Vec::with_capacity(combined_args.len() + 1);
        args.push(canonical_str.into_owned());
        args.extend(combined_args);
        return (node_bin, args);
    }

    (resolved.to_path_buf(), combined_args)
}

fn resolve_node_for_dsh_script(script_path: &Path, env: &BTreeMap<String, String>) -> PathBuf {
    if let Some(parent) = script_path.parent() {
        let sibling_name = if cfg!(windows) { "node.exe" } else { "node" };
        let sibling = parent.join(sibling_name);
        if sibling.is_file() {
            return sibling;
        }
    }

    LoginShellEnv::resolve_executable("node", env).unwrap_or_else(|| PathBuf::from("node"))
}
