use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nmd_protocol::id::ProviderId;
use nmd_protocol::mcp::McpServerConfig;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::agent_client::BoxFuture;
use crate::dsh::normalize::{
    DSH_DEFAULT_COMMAND, DshModelCatalog, DshPermissionCatalog, build_dsh_patch_spec,
    build_dsh_web_cli_args, ensure_npx_yes_arg, is_dsh_auth_error, is_dsh_js_entrypoint,
    parse_dsh_command_line, parse_dsh_launch_url_line, parse_dsh_model_catalog,
    parse_dsh_permission_catalog, remove_dsh_patch_file, write_dsh_patch_file,
};
use crate::dsh::transport::{
    DEFAULT_DSH_HTTP_TIMEOUT, DshRpcClient, DshRpcError, DshStreamEvent, DshStreamHandle,
    exchange_dsh_launch_token,
};
use crate::error::RuntimeError;
use crate::login_env::LoginShellEnv;
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};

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
    pub debug_log: bool,
}

#[derive(Clone, Debug)]
pub struct DshServerConfig {
    pub key: DshPoolKey,
    pub mcp_servers: Vec<McpServerConfig>,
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
    ) -> BoxFuture<'_, Result<DshBackendHandle, RuntimeError>>;
}

pub struct ProcessDshConnector;

impl DshServerConnector for ProcessDshConnector {
    fn connect(
        &self,
        config: &DshServerConfig,
    ) -> BoxFuture<'_, Result<DshBackendHandle, RuntimeError>> {
        let cfg = config.clone();

        Box::pin(async move {
            let mut env = LoginShellEnv::resolve();

            for key in &cfg.key.unset_env {
                env.remove(key);
            }

            for (key, value) in &cfg.key.env_overrides {
                env.insert(key.clone(), value.clone());
            }

            if !cfg.key.home_path.trim().is_empty() {
                env.insert("DSH_HOME".to_string(), cfg.key.home_path.clone());
            }

            env.entry("DSH_TELEMETRY_DISABLED".to_string())
                .or_insert_with(|| "1".to_string());

            if cfg.key.allow_bypass_permissions && !env.contains_key("DSH_PERMISSION_MODE") {
                env.insert(
                    "DSH_PERMISSION_MODE".to_string(),
                    "danger-full-access".to_string(),
                );
            }

            let patch_spec = build_dsh_patch_spec(&cfg.mcp_servers);

            for (key, value) in patch_spec.extra_env {
                env.insert(key, value);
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

                return Err(RuntimeError::not_found(format!(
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
                            return Err(RuntimeError::auth_required(stderr));
                        }

                        let detail = if stderr.is_empty() {
                            String::new()
                        } else {
                            format!(": {stderr}")
                        };

                        return Err(RuntimeError::internal(format!(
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

                    return Err(RuntimeError::internal(format!(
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

struct SharedDshInner {
    rpc: Option<Arc<DshRpcClient>>,
    backend: Option<DshBackendHandle>,
    catalog: Option<DshCatalog>,
    event_client_id: Option<String>,
    events_stream: Option<DshStreamHandle>,
    control_stream: Option<DshStreamHandle>,
    events_task: Option<JoinHandle<()>>,
    control_task: Option<JoinHandle<()>>,
    disconnect_task: Option<JoinHandle<()>>,
    subscribers: HashMap<u64, mpsc::UnboundedSender<DshServerMessage>>,
    session_routes: HashMap<String, u64>,
    child_session_routes: HashMap<String, u64>,
    projections_by_session: HashMap<String, Map<String, Value>>,
    jobs_by_session: HashMap<String, Vec<Value>>,
    pending_waterfall_owners: HashMap<String, u64>,
    idle_generation: u64,
    idle_task: Option<JoinHandle<()>>,
    disposed: bool,
}

/// Shared single-process `dsh --profile web` hub multiplexing multiple `DshClient`
/// sessions over HTTP `/api/*` and WebSocket `/api/remote.mux`.
pub struct DshSharedServer {
    config: DshServerConfig,
    connector: Arc<dyn DshServerConnector>,
    next_subscriber_id: AtomicU64,
    bootstrap_lock: AsyncMutex<()>,
    inner: Arc<Mutex<SharedDshInner>>,
}

impl DshSharedServer {
    pub fn new(config: DshServerConfig, connector: Arc<dyn DshServerConnector>) -> Arc<Self> {
        Arc::new(Self {
            config,
            connector,
            next_subscriber_id: AtomicU64::new(1),
            bootstrap_lock: AsyncMutex::new(()),
            inner: Arc::new(Mutex::new(SharedDshInner {
                rpc: None,
                backend: None,
                catalog: None,
                event_client_id: None,
                events_stream: None,
                control_stream: None,
                events_task: None,
                control_task: None,
                disconnect_task: None,
                subscribers: HashMap::new(),
                session_routes: HashMap::new(),
                child_session_routes: HashMap::new(),
                projections_by_session: HashMap::new(),
                jobs_by_session: HashMap::new(),
                pending_waterfall_owners: HashMap::new(),
                idle_generation: 0,
                idle_task: None,
                disposed: false,
            })),
        })
    }

    pub fn allow_bypass_permissions(&self) -> bool {
        self.config.key.allow_bypass_permissions
    }

    pub fn active_subscriber_count(&self) -> usize {
        self.inner.lock().subscribers.len()
    }

    pub fn is_running(&self) -> bool {
        let guard = self.inner.lock();

        guard.rpc.as_ref().is_some_and(|rpc| !rpc.is_closed())
    }

    pub fn get_session_projections(&self, session_id: &str) -> Option<Map<String, Value>> {
        self.inner
            .lock()
            .projections_by_session
            .get(session_id)
            .cloned()
    }

    pub fn get_session_jobs(&self, session_id: &str) -> Vec<Value> {
        self.inner
            .lock()
            .jobs_by_session
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn attach_subscriber(&self) -> (u64, mpsc::UnboundedReceiver<DshServerMessage>) {
        let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();

        let mut guard = self.inner.lock();

        guard.idle_generation = guard.idle_generation.saturating_add(1);

        if let Some(timer) = guard.idle_task.take() {
            timer.abort();
        }

        guard.subscribers.insert(id, tx);

        (id, rx)
    }

    pub fn register_session(&self, session_id: String, subscriber_id: u64) {
        let mut guard = self.inner.lock();

        if guard.subscribers.contains_key(&subscriber_id) {
            guard.child_session_routes.remove(&session_id);
            guard.session_routes.insert(session_id, subscriber_id);
        }
    }

    pub fn register_child_session(&self, child_session_id: String, subscriber_id: u64) {
        let mut guard = self.inner.lock();

        if guard.subscribers.contains_key(&subscriber_id)
            && !guard.session_routes.contains_key(&child_session_id)
        {
            guard
                .child_session_routes
                .insert(child_session_id, subscriber_id);
        }
    }

    pub fn unregister_child_sessions(&self, subscriber_id: u64) {
        self.inner
            .lock()
            .child_session_routes
            .retain(|_, &mut owner| owner != subscriber_id);
    }

    pub fn unregister_session(&self, session_id: &str, subscriber_id: u64) {
        let mut guard = self.inner.lock();

        if guard.session_routes.get(session_id) == Some(&subscriber_id) {
            guard.session_routes.remove(session_id);
        }
    }

    pub fn detach_subscriber(self: &Arc<Self>, subscriber_id: u64) {
        let should_schedule_idle = {
            let mut guard = self.inner.lock();

            guard.subscribers.remove(&subscriber_id);

            guard
                .session_routes
                .retain(|_, &mut owner| owner != subscriber_id);

            guard
                .child_session_routes
                .retain(|_, &mut owner| owner != subscriber_id);

            guard
                .pending_waterfall_owners
                .retain(|_, &mut owner| owner != subscriber_id);

            let no_subscribers = guard.subscribers.is_empty();
            let live = guard.rpc.is_some();

            if no_subscribers && live && !guard.disposed {
                guard.idle_generation = guard.idle_generation.saturating_add(1);

                Some(guard.idle_generation)
            } else {
                None
            }
        };

        if let Some(scheduled_gen) = should_schedule_idle {
            let server = Arc::clone(self);
            let delay = self.config.idle_shutdown;

            let handle = tokio::spawn(async move {
                sleep(delay).await;

                server.teardown_if_still_idle(scheduled_gen).await;
            });

            let mut guard = self.inner.lock();

            if let Some(old) = guard.idle_task.replace(handle) {
                old.abort();
            }
        }
    }

    /// Ensures the shared `dsh --profile web` server is started, cookie-authenticated,
    /// and connected over `/api/remote.mux` (`$events` + `session/control`), deduplicating
    /// concurrent startup calls.
    pub async fn ensure_ready(self: &Arc<Self>) -> Result<DshCatalog, RuntimeError> {
        {
            let guard = self.inner.lock();

            if guard.disposed {
                return Err(RuntimeError::not_ready(
                    "DeepSeek Harness shared server has been shut down",
                ));
            }

            if let (Some(catalog), Some(rpc)) = (&guard.catalog, &guard.rpc)
                && !rpc.is_closed()
            {
                return Ok(catalog.clone());
            }
        }

        let _bootstrap_guard = self.bootstrap_lock.lock().await;

        {
            let guard = self.inner.lock();

            if guard.disposed {
                return Err(RuntimeError::not_ready(
                    "DeepSeek Harness shared server has been shut down",
                ));
            }

            if let (Some(catalog), Some(rpc)) = (&guard.catalog, &guard.rpc)
                && !rpc.is_closed()
            {
                return Ok(catalog.clone());
            }
        }

        let backend = self.connector.connect(&self.config).await?;

        let auth =
            match exchange_dsh_launch_token(&backend.launch_url, DEFAULT_DSH_HTTP_TIMEOUT).await {
                Ok(auth) => auth,
                Err(error) => {
                    backend.terminate().await;

                    return Err(error);
                }
            };

        let (rpc, ws_closed_rx) = match DshRpcClient::connect(auth, DEFAULT_DSH_HTTP_TIMEOUT).await
        {
            Ok(pair) => pair,
            Err(error) => {
                backend.terminate().await;

                return Err(error);
            }
        };

        let (events_handle, mut events_rx) = match rpc.open_stream("$events", json!({})) {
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
                events_handle.cancel();
                rpc.close().await;
                backend.terminate().await;

                return Err(error);
            }
        };

        let (control_handle, mut control_rx) = match rpc.open_stream("session/control", json!({})) {
            Ok(pair) => pair,
            Err(error) => {
                events_handle.cancel();
                rpc.close().await;
                backend.terminate().await;

                return Err(error);
            }
        };

        let baseline = match wait_for_control_baseline(&mut control_rx).await {
            Ok(base) => base,
            Err(error) => {
                control_handle.cancel();
                events_handle.cancel();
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

        let events_task = spawn_events_router(
            Arc::clone(&self.inner),
            Arc::clone(&rpc),
            ready_info.client_id.clone(),
            events_rx,
        );

        let control_task = spawn_control_router(Arc::clone(&self.inner), control_rx);
        let disconnect_task = spawn_disconnect_watcher(Arc::clone(&self.inner), ws_closed_rx);

        let commit_outcome: Result<DetachedServerResources, DetachedServerResources> = {
            let mut guard = self.inner.lock();

            if guard.disposed {
                Err((
                    Some(rpc),
                    Some(backend),
                    Some(events_handle),
                    Some(control_handle),
                    Some(events_task),
                    Some(control_task),
                    Some(disconnect_task),
                ))
            } else {
                guard.projections_by_session = baseline.projections;
                guard.jobs_by_session = baseline.jobs;
                guard.event_client_id = Some(ready_info.client_id);
                guard.catalog = Some(catalog.clone());

                let prev_rpc = guard.rpc.replace(rpc);
                let prev_backend = guard.backend.replace(backend);
                let prev_events_handle = guard.events_stream.replace(events_handle);
                let prev_control_handle = guard.control_stream.replace(control_handle);
                let prev_events_task = guard.events_task.replace(events_task);
                let prev_control_task = guard.control_task.replace(control_task);
                let prev_disconnect_task = guard.disconnect_task.replace(disconnect_task);

                Ok((
                    prev_rpc,
                    prev_backend,
                    prev_events_handle,
                    prev_control_handle,
                    prev_events_task,
                    prev_control_task,
                    prev_disconnect_task,
                ))
            }
        };

        match commit_outcome {
            Ok(old_resources) => teardown_detached_resources(old_resources).await,
            Err(new_resources) => {
                teardown_detached_resources(new_resources).await;

                return Err(RuntimeError::not_ready(
                    "DeepSeek Harness shared server shut down during startup",
                ));
            }
        }

        Ok(catalog)
    }

    pub async fn call(self: &Arc<Self>, endpoint: &str, args: Value) -> Result<Value, DshRpcError> {
        self.ensure_ready().await.map_err(|err| DshRpcError {
            code: "gateway/not-ready".to_string(),
            message: err.to_string(),
            details: Value::Null,
        })?;

        let rpc = self.inner.lock().rpc.clone().ok_or_else(|| DshRpcError {
            code: "gateway/not-ready".to_string(),
            message: "DeepSeek Harness shared server is not running".to_string(),
            details: Value::Null,
        })?;

        rpc.call(endpoint, args).await
    }

    pub async fn open_stream(
        self: &Arc<Self>,
        endpoint: &str,
        args: Value,
    ) -> Result<(DshStreamHandle, mpsc::UnboundedReceiver<DshStreamEvent>), RuntimeError> {
        self.ensure_ready().await?;

        let rpc = self
            .inner
            .lock()
            .rpc
            .clone()
            .ok_or_else(|| RuntimeError::not_ready("DeepSeek Harness server is not running"))?;

        rpc.open_stream(endpoint, args)
    }

    pub async fn send_waterfall_result(&self, event_id: &str, outcome: Value) {
        let (rpc, client_id) = {
            let mut guard = self.inner.lock();

            guard.pending_waterfall_owners.remove(event_id);

            (guard.rpc.clone(), guard.event_client_id.clone())
        };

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
        let (resources, idle_task) = {
            let mut guard = self.inner.lock();

            guard.disposed = true;
            guard.catalog = None;
            guard.event_client_id = None;

            guard.session_routes.clear();
            guard.child_session_routes.clear();
            guard.pending_waterfall_owners.clear();
            guard.projections_by_session.clear();
            guard.jobs_by_session.clear();

            for (_, tx) in guard.subscribers.drain() {
                let _ = tx.send(DshServerMessage::ServerClosed {
                    reason: "DeepSeek Harness shared server shut down".to_string(),
                });
            }

            let detached = (
                guard.rpc.take(),
                guard.backend.take(),
                guard.events_stream.take(),
                guard.control_stream.take(),
                guard.events_task.take(),
                guard.control_task.take(),
                guard.disconnect_task.take(),
            );

            (detached, guard.idle_task.take())
        };

        if let Some(timer) = idle_task {
            timer.abort();
        }

        teardown_detached_resources(resources).await;
    }

    async fn teardown_if_still_idle(&self, expected_gen: u64) {
        let resources = {
            let mut guard = self.inner.lock();

            if guard.disposed
                || !guard.subscribers.is_empty()
                || guard.idle_generation != expected_gen
            {
                return;
            }

            guard.catalog = None;
            guard.event_client_id = None;

            guard.session_routes.clear();
            guard.child_session_routes.clear();
            guard.pending_waterfall_owners.clear();
            guard.projections_by_session.clear();
            guard.jobs_by_session.clear();

            guard.idle_task = None;

            (
                guard.rpc.take(),
                guard.backend.take(),
                guard.events_stream.take(),
                guard.control_stream.take(),
                guard.events_task.take(),
                guard.control_task.take(),
                guard.disconnect_task.take(),
            )
        };

        teardown_detached_resources(resources).await;
    }
}

/// Process pool caching one shared `DshSharedServer` per distinct `DshPoolKey`.
pub struct DshProcessPool {
    connector: Arc<dyn DshServerConnector>,
    idle_shutdown: Duration,
    startup_timeout: Duration,
    servers: Mutex<HashMap<DshPoolKey, Arc<DshSharedServer>>>,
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
            servers: Mutex::new(HashMap::new()),
        })
    }

    pub fn acquire(
        &self,
        key: DshPoolKey,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Arc<DshSharedServer> {
        self.acquire_with_debug_log(key, mcp_servers, None)
    }

    pub fn acquire_with_debug_log(
        &self,
        key: DshPoolKey,
        mcp_servers: Vec<McpServerConfig>,
        debug_log_path: Option<PathBuf>,
    ) -> Arc<DshSharedServer> {
        let mut guard = self.servers.lock();

        if let Some(existing) = guard.get(&key) {
            return Arc::clone(existing);
        }

        let server = DshSharedServer::new(
            DshServerConfig {
                key: key.clone(),
                mcp_servers,
                idle_shutdown: self.idle_shutdown,
                startup_timeout: self.startup_timeout,
                debug_log_path,
            },
            Arc::clone(&self.connector),
        );

        guard.insert(key, Arc::clone(&server));

        server
    }

    pub fn pool_size(&self) -> usize {
        self.servers.lock().len()
    }

    pub fn servers_for_provider(&self, provider_id: &ProviderId) -> Vec<Arc<DshSharedServer>> {
        self.servers
            .lock()
            .iter()
            .filter(|(key, _)| &key.provider_id == provider_id)
            .map(|(_, srv)| Arc::clone(srv))
            .collect()
    }

    /// Removes and shuts down pooled servers for `provider_id` (or all servers when `None`).
    pub async fn invalidate(&self, provider_id: Option<&ProviderId>) {
        let removed: Vec<Arc<DshSharedServer>> = {
            let mut guard = self.servers.lock();

            let keys: Vec<DshPoolKey> = guard
                .keys()
                .filter(|key| provider_id.is_none_or(|target| &key.provider_id == target))
                .cloned()
                .collect();

            keys.into_iter()
                .filter_map(|key| guard.remove(&key))
                .collect()
        };

        for server in removed {
            server.shutdown().await;
        }
    }

    pub async fn shutdown(&self) {
        let servers: Vec<Arc<DshSharedServer>> =
            self.servers.lock().drain().map(|(_, srv)| srv).collect();

        for server in servers {
            server.shutdown().await;
        }
    }
}

type DetachedServerResources = (
    Option<Arc<DshRpcClient>>,
    Option<DshBackendHandle>,
    Option<DshStreamHandle>,
    Option<DshStreamHandle>,
    Option<JoinHandle<()>>,
    Option<JoinHandle<()>>,
    Option<JoinHandle<()>>,
);

async fn teardown_detached_resources(resources: DetachedServerResources) {
    let (rpc, backend, events_handle, control_handle, events_task, control_task, disconnect_task) =
        resources;

    if let Some(handle) = events_task {
        handle.abort();
    }

    if let Some(handle) = control_task {
        handle.abort();
    }

    if let Some(handle) = disconnect_task {
        handle.abort();
    }

    if let Some(stream) = control_handle {
        stream.cancel();
    }

    if let Some(stream) = events_handle {
        stream.cancel();
    }

    if let Some(client) = rpc {
        client.close().await;
    }

    if let Some(handle) = backend {
        handle.terminate().await;
    }
}

struct EventsReadyInfo {
    client_id: String,
    host_home: Option<String>,
}

async fn wait_for_events_ready(
    events_rx: &mut mpsc::UnboundedReceiver<DshStreamEvent>,
) -> Result<EventsReadyInfo, RuntimeError> {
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
                            return Err(RuntimeError::internal(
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
                    return Err(RuntimeError::internal(
                        "DSH $events stream ended before ready frame",
                    ));
                }
                DshStreamEvent::Error(err) => return Err(err.to_runtime_error()),
            }
        }

        Err(RuntimeError::internal(
            "DSH $events channel closed before ready frame",
        ))
    })
    .await
    .map_err(|_| RuntimeError::internal("Timed out waiting for DSH $events ready frame"))?
}

struct ControlBaselineData {
    projections: HashMap<String, Map<String, Value>>,
    jobs: HashMap<String, Vec<Value>>,
}

async fn wait_for_control_baseline(
    control_rx: &mut mpsc::UnboundedReceiver<DshStreamEvent>,
) -> Result<ControlBaselineData, RuntimeError> {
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
                    return Err(RuntimeError::internal(
                        "DSH session/control stream ended before baseline",
                    ));
                }
                DshStreamEvent::Error(err) => return Err(err.to_runtime_error()),
            }
        }

        Err(RuntimeError::internal(
            "DSH session/control channel closed before baseline",
        ))
    })
    .await
    .map_err(|_| RuntimeError::internal("Timed out waiting for DSH session/control baseline"))?
}

fn spawn_events_router(
    inner: Arc<Mutex<SharedDshInner>>,
    rpc: Arc<DshRpcClient>,
    client_id: String,
    mut events_rx: mpsc::UnboundedReceiver<DshStreamEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = events_rx.recv().await {
            let DshStreamEvent::Item(frame) = event else {
                break;
            };

            let Some(frame_type) = frame.get("type").and_then(Value::as_str) else {
                continue;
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
                            let inner_clone = Arc::clone(&inner);
                            let rpc_clone = Arc::clone(&rpc);

                            tokio::spawn(async move {
                                if let Ok(val) =
                                    rpc_clone.call("session/modelCatalog", json!({})).await
                                    && let Some(fresh) = parse_dsh_model_catalog(&val)
                                {
                                    let targets: Vec<mpsc::UnboundedSender<DshServerMessage>> = {
                                        let mut guard = inner_clone.lock();

                                        if let Some(cat) = guard.catalog.as_mut() {
                                            cat.models = Some(fresh.clone());
                                        }

                                        guard.subscribers.values().cloned().collect()
                                    };

                                    for tx in targets {
                                        let _ = tx.send(DshServerMessage::ModelCatalogUpdated(
                                            fresh.clone(),
                                        ));
                                    }
                                }
                            });
                        }
                        "permission-presets/catalog-changed" => {
                            let inner_clone = Arc::clone(&inner);
                            let rpc_clone = Arc::clone(&rpc);

                            tokio::spawn(async move {
                                if let Ok(val) =
                                    rpc_clone.call("permissionPresets/catalog", json!({})).await
                                    && let Some(fresh) = parse_dsh_permission_catalog(&val)
                                {
                                    let targets: Vec<mpsc::UnboundedSender<DshServerMessage>> = {
                                        let mut guard = inner_clone.lock();

                                        if let Some(cat) = guard.catalog.as_mut() {
                                            cat.permissions = Some(fresh.clone());
                                        }

                                        guard.subscribers.values().cloned().collect()
                                    };

                                    for tx in targets {
                                        let _ =
                                            tx.send(DshServerMessage::PermissionCatalogUpdated(
                                                fresh.clone(),
                                            ));
                                    }
                                }
                            });
                        }
                        "commands/change" => {
                            let targets: Vec<mpsc::UnboundedSender<DshServerMessage>> =
                                inner.lock().subscribers.values().cloned().collect();

                            for tx in targets {
                                let _ = tx.send(DshServerMessage::CommandsChanged);
                            }
                        }
                        "api-session/error" => {
                            if let Some(items) = args
                                && let (Some(sid), Some(msg)) = (
                                    items.first().and_then(Value::as_str),
                                    items.get(1).and_then(Value::as_str),
                                )
                            {
                                let target = {
                                    let guard = inner.lock();

                                    guard
                                        .session_routes
                                        .get(sid)
                                        .or_else(|| guard.child_session_routes.get(sid))
                                        .and_then(|sub| guard.subscribers.get(sub))
                                        .cloned()
                                };

                                if let Some(tx) = target {
                                    let _ = tx.send(DshServerMessage::SessionError {
                                        session_id: sid.to_string(),
                                        message: msg.to_string(),
                                    });
                                }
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
                        continue;
                    }

                    let target = {
                        let mut guard = inner.lock();

                        let sub_id = guard
                            .session_routes
                            .get(agent_id)
                            .or_else(|| guard.child_session_routes.get(agent_id))
                            .copied();

                        if let Some(sub_id) = sub_id
                            && let Some(tx) = guard.subscribers.get(&sub_id).cloned()
                        {
                            guard
                                .pending_waterfall_owners
                                .insert(event_id.clone(), sub_id);

                            Some(tx)
                        } else {
                            None
                        }
                    };

                    if let Some(tx) = target {
                        let _ = tx.send(DshServerMessage::WaterfallRequest {
                            agent_id: agent_id.to_string(),
                            event: event_name,
                            event_id,
                            request,
                        });
                    } else {
                        let rpc_clone = Arc::clone(&rpc);
                        let cid = client_id.clone();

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
                    if let Some(event_id) = frame.get("eventId").and_then(Value::as_str) {
                        let target = {
                            let mut guard = inner.lock();

                            guard
                                .pending_waterfall_owners
                                .remove(event_id)
                                .and_then(|sub_id| guard.subscribers.get(&sub_id).cloned())
                        };

                        if let Some(tx) = target {
                            let _ = tx.send(DshServerMessage::WaterfallCancelled {
                                event_id: event_id.to_string(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    })
}

fn spawn_control_router(
    inner: Arc<Mutex<SharedDshInner>>,
    mut control_rx: mpsc::UnboundedReceiver<DshStreamEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = control_rx.recv().await {
            let DshStreamEvent::Item(frame) = event else {
                break;
            };

            let Some(frame_type) = frame.get("type").and_then(Value::as_str) else {
                continue;
            };

            let Some(session_id) = frame.get("sessionId").and_then(Value::as_str) else {
                continue;
            };

            match frame_type {
                "jobs" => {
                    let jobs = frame
                        .get("jobs")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();

                    let target = {
                        let mut guard = inner.lock();

                        guard
                            .jobs_by_session
                            .insert(session_id.to_string(), jobs.clone());

                        guard
                            .session_routes
                            .get(session_id)
                            .and_then(|sub| guard.subscribers.get(sub))
                            .cloned()
                    };

                    if let Some(tx) = target {
                        let _ = tx.send(DshServerMessage::JobsUpdated { jobs });
                    }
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
                        continue;
                    }

                    let target = {
                        let mut guard = inner.lock();

                        let entry = guard
                            .projections_by_session
                            .entry(session_id.to_string())
                            .or_default();

                        for (k, v) in &updates {
                            entry.insert(k.clone(), v.clone());
                        }

                        guard
                            .session_routes
                            .get(session_id)
                            .or_else(|| guard.child_session_routes.get(session_id))
                            .and_then(|sub| guard.subscribers.get(sub))
                            .cloned()
                    };

                    if let Some(tx) = target {
                        for (key, value) in updates {
                            let _ = tx.send(DshServerMessage::ProjectionUpdated {
                                session_id: session_id.to_string(),
                                key,
                                value,
                                seq,
                            });
                        }
                    }
                }
                "status" => {
                    let status = frame
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();

                    if status.is_empty() {
                        continue;
                    }

                    let targets: Vec<mpsc::UnboundedSender<DshServerMessage>> = {
                        let guard = inner.lock();

                        if let Some(tx) = guard
                            .session_routes
                            .get(session_id)
                            .or_else(|| guard.child_session_routes.get(session_id))
                            .and_then(|sub| guard.subscribers.get(sub))
                            .cloned()
                        {
                            vec![tx]
                        } else if status.eq_ignore_ascii_case("running") {
                            guard.subscribers.values().cloned().collect()
                        } else {
                            Vec::new()
                        }
                    };

                    for tx in targets {
                        let _ = tx.send(DshServerMessage::SessionStatusUpdated {
                            session_id: session_id.to_string(),
                            status: status.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
    })
}

fn spawn_disconnect_watcher(
    inner: Arc<Mutex<SharedDshInner>>,
    mut ws_closed_rx: mpsc::UnboundedReceiver<String>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Some(reason) = ws_closed_rx.recv().await else {
            return;
        };

        let (targets, old_backend, events_task, control_task, events_stream, control_stream) = {
            let mut guard = inner.lock();

            guard.rpc = None;
            guard.catalog = None;
            guard.event_client_id = None;

            guard.session_routes.clear();
            guard.child_session_routes.clear();
            guard.pending_waterfall_owners.clear();

            let subs: Vec<mpsc::UnboundedSender<DshServerMessage>> =
                guard.subscribers.values().cloned().collect();

            (
                subs,
                guard.backend.take(),
                guard.events_task.take(),
                guard.control_task.take(),
                guard.events_stream.take(),
                guard.control_stream.take(),
            )
        };

        if let Some(handle) = events_task {
            handle.abort();
        }

        if let Some(handle) = control_task {
            handle.abort();
        }

        if let Some(stream) = control_stream {
            stream.cancel();
        }

        if let Some(stream) = events_stream {
            stream.cancel();
        }

        if let Some(backend) = old_backend {
            backend.terminate().await;
        }

        for tx in targets {
            let _ = tx.send(DshServerMessage::ServerClosed {
                reason: reason.clone(),
            });
        }
    })
}

fn build_dsh_spawn_program_and_args(
    resolved: &Path,
    prefix_args: &[String],
    web_cli_args: &[String],
    env: &BTreeMap<String, String>,
) -> (PathBuf, Vec<String>) {
    if let Some((node_bin, script_path)) =
        LoginShellEnv::unwrap_windows_npm_shim_with_env(resolved, env)
    {
        let mut args = Vec::with_capacity(1 + prefix_args.len() + web_cli_args.len());

        args.push(script_path.to_string_lossy().to_string());
        args.extend(prefix_args.iter().cloned());
        args.extend(web_cli_args.iter().cloned());

        return (node_bin, args);
    }

    let canonical = fs::canonicalize(resolved).unwrap_or_else(|_| resolved.to_path_buf());
    let canonical_str = canonical.to_string_lossy();

    if is_dsh_js_entrypoint(&canonical_str) {
        let node_bin = resolve_node_for_dsh_script(resolved, env);

        let mut args = Vec::with_capacity(1 + prefix_args.len() + web_cli_args.len());

        args.push(canonical_str.into_owned());
        args.extend(prefix_args.iter().cloned());
        args.extend(web_cli_args.iter().cloned());

        return (node_bin, args);
    }

    let mut args = Vec::with_capacity(prefix_args.len() + web_cli_args.len());

    args.extend(prefix_args.iter().cloned());
    args.extend(web_cli_args.iter().cloned());

    (resolved.to_path_buf(), args)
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
