use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nmd_agent_core::agent_client::{BoxFuture, ClientIdentity};
use nmd_agent_core::backend_pool::{
    BootstrapOutcome, HasProviderId, MultiplexedBackendHost, MultiplexedProtocol, PooledServer,
    ProtocolEventOutcome, RouteDispatcher, SharedBackendPool,
};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::json_rpc::{
    DEFAULT_JSON_RPC_TIMEOUT, JsonRpcClient, JsonRpcEvent, JsonRpcId, JsonRpcResponder,
    PendingJsonRpcCall,
};
use nmd_agent_core::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use nmd_agent_core::provider_env::{apply_env_overrides_and_unsets, get_env_value, set_env_key};
use nmd_agent_core::stdio_transport::{StdioIncoming, StdioLineTransport, StdioTransportConfig};
use nmd_base::id::ProviderId;
use nmd_platform::ProcessTracker;
use nmd_platform::login_env::LoginShellEnv;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::codex::normalize::{
    CODEX_BYPASS_PERMISSIONS_FLAG, CodexModelDescriptor, extract_codex_parent_thread_id,
    extract_codex_thread_id, is_codex_auth_error, parse_codex_models,
    parse_version_from_user_agent,
};

pub const DEFAULT_CODEX_IDLE_SHUTDOWN: Duration = Duration::from_secs(300);

const CODEX_BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(15);
const CODEX_ENV_PROVIDER_ID: &str = "niumadev_env";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CodexPoolKey {
    pub provider_id: ProviderId,
    pub binary_path: String,
    pub home_path: String,
    pub allow_bypass_permissions: bool,
    pub extra_args: Vec<String>,
    pub env_overrides: BTreeMap<String, String>,
    pub unset_env: Vec<String>,
    pub debug_log: bool,
}

impl HasProviderId for CodexPoolKey {
    fn provider_id(&self) -> &ProviderId {
        &self.provider_id
    }
}

#[derive(Clone, Debug)]
pub struct CodexServerConfig {
    pub key: CodexPoolKey,
    pub transport_config: StdioTransportConfig,
    pub idle_shutdown: Duration,
    pub debug_log_path: Option<PathBuf>,
    pub client_identity: ClientIdentity,
}

#[derive(Clone, Debug)]
pub struct CodexCatalog {
    pub agent_version: Option<String>,
    pub models: Vec<CodexModelDescriptor>,
    pub requires_auth: bool,
    pub account: Option<Value>,
}

pub enum CodexServerMessage {
    Notification {
        method: String,
        params: Value,
        thread_id: Option<String>,
    },
    ServerRequest {
        id: JsonRpcId,
        method: String,
        params: Value,
        thread_id: Option<String>,
        responder: JsonRpcResponder,
    },
    ServerClosed {
        reason: String,
    },
}

pub struct ConnectedCodexServer {
    pub transport: Arc<StdioLineTransport>,
    pub incoming_rx: mpsc::Receiver<StdioIncoming>,
    pub process: Option<ManagedProcess>,
}

/// Strategy spawning or connecting one shared `codex app-server --stdio` backend process.
pub trait CodexServerConnector: Send + Sync {
    fn connect(
        &self,
        config: &CodexServerConfig,
    ) -> BoxFuture<'_, Result<ConnectedCodexServer, ChatError>>;
}

pub struct ProcessCodexConnector;

fn is_model_provider_assignment(expr: &str) -> bool {
    let trimmed = expr.trim_start();
    let Some(after_key) = trimmed.strip_prefix("model_provider") else {
        return false;
    };
    after_key.trim_start().starts_with('=')
}

fn extra_args_specify_model_provider(extra_args: &[String]) -> bool {
    let mut iter = extra_args.iter();

    while let Some(arg) = iter.next() {
        let trimmed = arg.trim();

        if trimmed == "-c" || trimmed == "--config" {
            if let Some(val) = iter.next()
                && is_model_provider_assignment(val)
            {
                return true;
            }
        } else if let Some(rest) = trimmed
            .strip_prefix("--config=")
            .or_else(|| trimmed.strip_prefix("-c"))
            && is_model_provider_assignment(rest)
        {
            return true;
        }
    }

    false
}

fn toml_basic_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{}\"", value.replace('"', "\\\"")))
}

/// Builds temporary `-c` CLI config overrides for `codex app-server --stdio` when a provider
/// configures `OPENAI_BASE_URL`, `OPENAI_API_KEY`, or `CODEX_API_KEY` (via Custom API settings or
/// explicit env overrides).
///
/// `codex app-server` ignores raw OpenAI env vars unless an explicit `model_provider` is active;
/// injecting a synthetic provider referencing `env_key` keeps credentials out of argv while
/// routing requests to the configured endpoint and bypassing `~/.codex/config.toml` / ChatGPT OAuth.
pub(crate) fn build_codex_env_config_override_args(
    env_overrides: &BTreeMap<String, String>,
    effective_env: &BTreeMap<String, String>,
    extra_args: &[String],
) -> Vec<String> {
    if extra_args_specify_model_provider(extra_args) {
        return Vec::new();
    }

    let has_override_base =
        get_env_value(env_overrides, "OPENAI_BASE_URL").is_some_and(|val| !val.trim().is_empty());
    let has_override_openai_key =
        get_env_value(env_overrides, "OPENAI_API_KEY").is_some_and(|val| !val.trim().is_empty());
    let has_override_codex_key =
        get_env_value(env_overrides, "CODEX_API_KEY").is_some_and(|val| !val.trim().is_empty());

    if !has_override_base && !has_override_openai_key && !has_override_codex_key {
        return Vec::new();
    }

    let base_url = get_env_value(effective_env, "OPENAI_BASE_URL")
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .unwrap_or(DEFAULT_OPENAI_BASE_URL);

    let env_key = if get_env_value(effective_env, "OPENAI_API_KEY")
        .is_some_and(|val| !val.trim().is_empty())
    {
        Some("OPENAI_API_KEY")
    } else if get_env_value(effective_env, "CODEX_API_KEY")
        .is_some_and(|val| !val.trim().is_empty())
    {
        Some("CODEX_API_KEY")
    } else {
        None
    };

    let mut args = vec![
        "-c".to_string(),
        format!(
            "model_provider={}",
            toml_basic_string(CODEX_ENV_PROVIDER_ID)
        ),
        "-c".to_string(),
        format!(
            "model_providers.{CODEX_ENV_PROVIDER_ID}.name={}",
            toml_basic_string(CODEX_ENV_PROVIDER_ID)
        ),
        "-c".to_string(),
        format!(
            "model_providers.{CODEX_ENV_PROVIDER_ID}.base_url={}",
            toml_basic_string(base_url)
        ),
    ];

    if let Some(key_name) = env_key {
        args.push("-c".to_string());
        args.push(format!(
            "model_providers.{CODEX_ENV_PROVIDER_ID}.env_key={}",
            toml_basic_string(key_name)
        ));
    }

    args
}

impl CodexServerConnector for ProcessCodexConnector {
    fn connect(
        &self,
        config: &CodexServerConfig,
    ) -> BoxFuture<'_, Result<ConnectedCodexServer, ChatError>> {
        let cfg = config.clone();

        Box::pin(async move {
            let mut env = LoginShellEnv::resolve_async().await;
            apply_env_overrides_and_unsets(&mut env, &cfg.key.env_overrides, &cfg.key.unset_env);

            if !cfg.key.home_path.trim().is_empty() {
                set_env_key(&mut env, "CODEX_HOME", cfg.key.home_path.clone());
            }

            let binary = if cfg.key.binary_path.trim().is_empty() {
                "codex"
            } else {
                cfg.key.binary_path.trim()
            };

            let mut cli_args = Vec::new();

            if cfg.key.allow_bypass_permissions {
                cli_args.push(CODEX_BYPASS_PERMISSIONS_FLAG.to_string());
            }

            cli_args.push("app-server".to_string());
            cli_args.push("--stdio".to_string());

            cli_args.extend(build_codex_env_config_override_args(
                &cfg.key.env_overrides,
                &env,
                &cfg.key.extra_args,
            ));

            for arg in &cfg.key.extra_args {
                if !arg.trim().is_empty() {
                    cli_args.push(arg.clone());
                }
            }

            let spec = ProcessLaunchSpec::prepare_cli(
                binary,
                cli_args,
                env,
                None,
                cfg.key.unset_env,
                cfg.debug_log_path,
            );
            let (process, stdin, stdout) = ManagedProcess::spawn(&spec)?;
            let (transport, incoming_rx) =
                StdioLineTransport::start(stdout, stdin, cfg.transport_config);

            Ok(ConnectedCodexServer {
                transport,
                incoming_rx,
                process: Some(process),
            })
        })
    }
}

struct CodexProtocol {
    connector: Arc<dyn CodexServerConnector>,
}

struct CodexRunning {
    rpc: Arc<JsonRpcClient>,
    rpc_events: mpsc::UnboundedReceiver<JsonRpcEvent>,
    process: Option<ManagedProcess>,
}

#[derive(Clone)]
struct CodexReady {
    catalog: CodexCatalog,
    rpc: Option<Arc<JsonRpcClient>>,
}

#[derive(Default)]
struct CodexRoutes {
    thread_routes: HashMap<String, u64>,
    child_to_parent: HashMap<String, String>,
}

impl CodexRoutes {
    fn resolve_subscriber(&self, thread_id: &str) -> Option<u64> {
        let mut current = thread_id;

        for _ in 0..16 {
            if let Some(&sub_id) = self.thread_routes.get(current) {
                return Some(sub_id);
            }
            let Some(parent) = self.child_to_parent.get(current) else {
                break;
            };

            current = parent.as_str();
        }

        None
    }

    fn prune_orphan_children(&mut self) {
        let valid_children: Vec<String> = self
            .child_to_parent
            .keys()
            .filter(|child| self.resolve_subscriber(child).is_some())
            .cloned()
            .collect();

        self.child_to_parent
            .retain(|child, _| valid_children.iter().any(|keep| keep == child));
    }
}

enum CodexRouteCmd {
    Register {
        thread_id: String,
        subscriber_id: u64,
    },
    RegisterChild {
        child_thread_id: String,
        parent_thread_id: String,
    },
    Unregister {
        thread_id: String,
        subscriber_id: u64,
    },
}

#[derive(Clone, Default)]
struct CodexSnapshot {
    rpc: Option<Arc<JsonRpcClient>>,
    account: Option<Value>,
}

impl MultiplexedProtocol for CodexProtocol {
    type Config = CodexServerConfig;

    type Running = CodexRunning;

    type Ready = CodexReady;

    type Message = CodexServerMessage;

    type RouteCmd = CodexRouteCmd;

    type Routes = CodexRoutes;

    type Event = JsonRpcEvent;

    type Snapshot = CodexSnapshot;

    const SHUTDOWN_MESSAGE: &'static str = "Codex shared server has been shut down";

    fn idle_shutdown(config: &Self::Config) -> Duration {
        config.idle_shutdown
    }

    fn make_closed_message(reason: String) -> Self::Message {
        CodexServerMessage::ServerClosed { reason }
    }

    fn bootstrap(
        &self,
        config: Self::Config,
    ) -> BoxFuture<'static, Result<BootstrapOutcome<Self::Running, Self::Ready>, ChatError>> {
        let connector = Arc::clone(&self.connector);

        Box::pin(async move {
            let connected = connector.connect(&config).await?;
            let (rpc, rpc_events) =
                JsonRpcClient::start(connected.transport, connected.incoming_rx);

            let init_result = rpc
                .request(
                    "initialize",
                    json!({
                        "clientInfo": {
                            "name": config.client_identity.name,
                            "version": config.client_identity.version,
                        },
                        "capabilities": {
                            "experimentalApi": true,
                            "requestAttestation": false,
                        }
                    }),
                    CODEX_BOOTSTRAP_TIMEOUT,
                )
                .await;

            let init_response = match init_result {
                Ok(resp) => resp,
                Err(error) => {
                    rpc.close().await;
                    if let Some(process) = connected.process {
                        process.terminate(DEFAULT_TERMINATE_GRACE).await;
                    }
                    return Err(error);
                }
            };

            let _ = rpc.notify("initialized", Value::Null).await;
            let agent_version = init_response
                .get("userAgent")
                .and_then(Value::as_str)
                .and_then(parse_version_from_user_agent);

            let account_resp = rpc
                .request(
                    "account/read",
                    json!({ "refreshToken": false }),
                    CODEX_BOOTSTRAP_TIMEOUT,
                )
                .await;

            let (requires_auth, account) = match account_resp {
                Ok(resp) => {
                    let needs_auth = resp.get("requiresOpenaiAuth").and_then(Value::as_bool)
                        == Some(true)
                        && resp.get("account").is_none_or(Value::is_null);
                    (needs_auth, Some(resp))
                }
                Err(error) if is_codex_auth_error(&error.user_message()) => (true, None),
                Err(_) => (false, None),
            };

            if requires_auth {
                rpc.close().await;

                if let Some(process) = connected.process {
                    process.terminate(DEFAULT_TERMINATE_GRACE).await;
                }

                return Ok(BootstrapOutcome::NotStarted(CodexReady {
                    catalog: CodexCatalog {
                        agent_version,
                        models: Vec::new(),
                        requires_auth: true,
                        account,
                    },
                    rpc: None,
                }));
            }

            let models = match rpc
                .request("model/list", json!({}), DEFAULT_JSON_RPC_TIMEOUT)
                .await
            {
                Ok(resp) => parse_codex_models(&resp),
                Err(_) => Vec::new(),
            };

            let catalog = CodexCatalog {
                agent_version,
                models,
                requires_auth: false,
                account,
            };

            Ok(BootstrapOutcome::Running {
                ready: CodexReady {
                    catalog,
                    rpc: Some(Arc::clone(&rpc)),
                },
                running: CodexRunning {
                    rpc,
                    rpc_events,
                    process: connected.process,
                },
            })
        })
    }

    fn is_running_alive(running: &Self::Running) -> bool {
        !running.rpc.is_closed()
    }

    fn process_tracker(running: &Self::Running) -> Option<ProcessTracker> {
        running
            .process
            .as_ref()
            .and_then(ManagedProcess::process_tracker)
    }

    fn build_snapshot(
        running: Option<&Self::Running>,
        ready: Option<&Self::Ready>,
        _routes: &Self::Routes,
    ) -> Self::Snapshot {
        CodexSnapshot {
            rpc: running.map(|r| Arc::clone(&r.rpc)),
            account: ready.and_then(|r| r.catalog.account.clone()),
        }
    }

    fn next_event<'a>(running: &'a mut Self::Running) -> BoxFuture<'a, Option<Self::Event>> {
        Box::pin(running.rpc_events.recv())
    }

    fn handle_event(
        _running: &mut Self::Running,
        _ready: &mut Self::Ready,
        routes: &mut Self::Routes,
        subscribers: &HashMap<u64, mpsc::UnboundedSender<Self::Message>>,
        event: Self::Event,
        _dispatcher: &RouteDispatcher<Self>,
    ) -> ProtocolEventOutcome {
        match event {
            JsonRpcEvent::Notification { method, params } => {
                let thread_id = extract_codex_thread_id(&params);

                if let Some(tid) = thread_id.as_deref() {
                    if method == "thread/started"
                        && routes.resolve_subscriber(tid).is_none()
                        && let Some(parent_id) = extract_codex_parent_thread_id(&params)
                        && parent_id != tid
                        && routes.resolve_subscriber(&parent_id).is_some()
                    {
                        routes.child_to_parent.insert(tid.to_string(), parent_id);
                    }

                    if let Some(tx) = routes
                        .resolve_subscriber(tid)
                        .and_then(|sub_id| subscribers.get(&sub_id))
                    {
                        let _ = tx.send(CodexServerMessage::Notification {
                            method,
                            params,
                            thread_id,
                        });
                    }
                } else if method == "account/rateLimits/updated" {
                    if let Some(tx) = subscribers.values().next() {
                        let _ = tx.send(CodexServerMessage::Notification {
                            method,
                            params,
                            thread_id: None,
                        });
                    }
                } else if method == "error" {
                    for tx in subscribers.values() {
                        let _ = tx.send(CodexServerMessage::Notification {
                            method: method.clone(),
                            params: params.clone(),
                            thread_id: None,
                        });
                    }
                }

                ProtocolEventOutcome::Continue {
                    snapshot_dirty: false,
                }
            }
            JsonRpcEvent::ServerRequest {
                id,
                method,
                params,
                responder,
            } => {
                let thread_id = extract_codex_thread_id(&params);
                let direct = thread_id
                    .as_deref()
                    .and_then(|tid| routes.resolve_subscriber(tid));

                let resolved = direct.or_else(|| {
                    let parent_id = extract_codex_parent_thread_id(&params)?;
                    let owner = routes.resolve_subscriber(&parent_id)?;

                    if let Some(tid) = thread_id.as_deref()
                        && tid != parent_id
                    {
                        routes.child_to_parent.insert(tid.to_string(), parent_id);
                    }

                    Some(owner)
                });

                if let Some(tx) = resolved.and_then(|sub_id| subscribers.get(&sub_id)) {
                    let _ = tx.send(CodexServerMessage::ServerRequest {
                        id,
                        method,
                        params,
                        thread_id,
                        responder,
                    });
                } else {
                    let _ =
                        responder.respond_error(-32001, "Target Codex thread is not subscribed");
                }

                ProtocolEventOutcome::Continue {
                    snapshot_dirty: false,
                }
            }
            JsonRpcEvent::Closed { reason } => ProtocolEventOutcome::Closed { reason },
        }
    }

    fn handle_route_cmd(
        _running: Option<&mut Self::Running>,
        _ready: Option<&mut Self::Ready>,
        routes: &mut Self::Routes,
        subscribers: &HashMap<u64, mpsc::UnboundedSender<Self::Message>>,
        cmd: Self::RouteCmd,
    ) -> bool {
        match cmd {
            CodexRouteCmd::Register {
                thread_id,
                subscriber_id,
            } => {
                if subscribers.contains_key(&subscriber_id) {
                    routes.child_to_parent.remove(&thread_id);
                    routes.thread_routes.insert(thread_id, subscriber_id);
                }
            }
            CodexRouteCmd::RegisterChild {
                child_thread_id,
                parent_thread_id,
            } => {
                if !routes.thread_routes.contains_key(&child_thread_id) {
                    routes
                        .child_to_parent
                        .insert(child_thread_id, parent_thread_id);
                }
            }
            CodexRouteCmd::Unregister {
                thread_id,
                subscriber_id,
            } => {
                if routes.thread_routes.get(&thread_id) == Some(&subscriber_id) {
                    routes.thread_routes.remove(&thread_id);
                    routes.prune_orphan_children();
                }
            }
        }

        false
    }

    fn on_subscriber_detached(routes: &mut Self::Routes, subscriber_id: u64) {
        routes
            .thread_routes
            .retain(|_, &mut owner| owner != subscriber_id);
        routes.prune_orphan_children();
    }

    fn clear_routes_on_teardown(routes: &mut Self::Routes, _clear_caches: bool) {
        routes.thread_routes.clear();
        routes.child_to_parent.clear();
    }

    fn teardown(running: Self::Running) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            running.rpc.close().await;
            if let Some(process) = running.process {
                process.terminate(DEFAULT_TERMINATE_GRACE).await;
            }
        })
    }
}

/// Shared single-process `codex app-server --stdio` connection multiplexing multiple
/// `CodexClient` chats keyed by `threadId`, backed by a single-owner Tokio actor.
pub struct CodexSharedServer {
    allow_bypass_permissions: bool,
    host: MultiplexedBackendHost<CodexProtocol>,
}

impl CodexSharedServer {
    pub fn new(config: CodexServerConfig, connector: Arc<dyn CodexServerConnector>) -> Arc<Self> {
        let allow_bypass_permissions = config.key.allow_bypass_permissions;
        let protocol = Arc::new(CodexProtocol { connector });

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

    #[cfg(test)]
    pub(crate) fn is_disposed(&self) -> bool {
        self.host.is_disposed()
    }

    pub fn cached_account(&self) -> Option<Value> {
        self.host.read_snapshot(|snap| snap.account.clone())
    }

    pub fn attach_subscriber(&self) -> (u64, mpsc::UnboundedReceiver<CodexServerMessage>) {
        self.host.attach_subscriber()
    }

    pub fn register_thread(&self, thread_id: String, subscriber_id: u64) {
        self.host.send_route(CodexRouteCmd::Register {
            thread_id,
            subscriber_id,
        });
    }

    pub fn register_child_thread(&self, child_thread_id: String, parent_thread_id: String) {
        if child_thread_id.is_empty()
            || parent_thread_id.is_empty()
            || child_thread_id == parent_thread_id
        {
            return;
        }

        self.host.send_route(CodexRouteCmd::RegisterChild {
            child_thread_id,
            parent_thread_id,
        });
    }

    pub fn unregister_thread(&self, thread_id: &str, subscriber_id: u64) {
        self.host.send_route(CodexRouteCmd::Unregister {
            thread_id: thread_id.to_string(),
            subscriber_id,
        });
    }

    pub fn detach_subscriber(self: &Arc<Self>, subscriber_id: u64) {
        self.host.detach_subscriber(subscriber_id);
    }

    /// Ensures the shared `codex app-server` is started and initialized, deduplicating
    /// concurrent startup calls so only one process is spawned per pool key.
    pub async fn ensure_ready(self: &Arc<Self>) -> Result<CodexCatalog, ChatError> {
        Ok(self.host.ensure_ready().await?.catalog)
    }

    pub async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<Value, ChatError> {
        let ready = self.host.ensure_ready().await?;
        let rpc = ready
            .rpc
            .ok_or_else(|| ChatError::not_ready("Codex app-server is not running"))?;
        rpc.request(method, params, DEFAULT_JSON_RPC_TIMEOUT).await
    }

    pub async fn enqueue_request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<PendingJsonRpcCall, ChatError> {
        let ready = self.host.ensure_ready().await?;
        let rpc = ready
            .rpc
            .ok_or_else(|| ChatError::not_ready("Codex app-server is not running"))?;
        rpc.enqueue_request(method, params, DEFAULT_JSON_RPC_TIMEOUT)
    }

    /// Reads Codex account rate limits from an already-running shared server without starting
    /// a new pooled process. Returns `Ok(None)` when the server is not currently running.
    pub async fn read_rate_limits_if_running(
        &self,
        timeout_duration: Duration,
    ) -> Result<Option<(Option<Value>, Option<Value>)>, ChatError> {
        let (rpc, cached_account) = self.host.read_snapshot(|snap| {
            let rpc = snap.rpc.clone().filter(|client| !client.is_closed());
            (rpc, snap.account.clone())
        });

        let Some(rpc) = rpc else {
            return Ok(None);
        };

        let account = match cached_account {
            Some(acc) if acc.get("account").is_some_and(|v| !v.is_null()) => Some(acc),
            _ => rpc
                .request(
                    "account/read",
                    json!({ "refreshToken": false }),
                    timeout_duration,
                )
                .await
                .ok(),
        };

        if codex_account_skips_rate_limits(account.as_ref()) {
            return Ok(Some((None, account)));
        }

        let response = rpc
            .request("account/rateLimits/read", Value::Null, timeout_duration)
            .await?;

        Ok(Some((Some(response), account)))
    }

    pub async fn shutdown(&self) {
        self.host.shutdown().await;
    }
}

impl PooledServer for CodexSharedServer {
    fn shutdown_pooled(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.shutdown())
    }
}

/// Process pool caching one shared `CodexSharedServer` per distinct `CodexPoolKey`
/// (provider, binary, `CODEX_HOME`, bypass flag, args, and environment overrides).
pub struct CodexProcessPool {
    connector: Arc<dyn CodexServerConnector>,
    idle_shutdown: Duration,
    transport_config: StdioTransportConfig,
    client_identity: ClientIdentity,
    pool: SharedBackendPool<CodexPoolKey, CodexSharedServer>,
}

impl CodexProcessPool {
    pub fn new(connector: Arc<dyn CodexServerConnector>) -> Arc<Self> {
        Self::with_client_identity(connector, ClientIdentity::default())
    }

    pub fn with_client_identity(
        connector: Arc<dyn CodexServerConnector>,
        client_identity: ClientIdentity,
    ) -> Arc<Self> {
        Self::with_options_and_identity(
            connector,
            DEFAULT_CODEX_IDLE_SHUTDOWN,
            StdioTransportConfig::default(),
            client_identity,
        )
    }

    pub fn with_options(
        connector: Arc<dyn CodexServerConnector>,
        idle_shutdown: Duration,
        transport_config: StdioTransportConfig,
    ) -> Arc<Self> {
        Self::with_options_and_identity(
            connector,
            idle_shutdown,
            transport_config,
            ClientIdentity::default(),
        )
    }

    pub fn with_options_and_identity(
        connector: Arc<dyn CodexServerConnector>,
        idle_shutdown: Duration,
        transport_config: StdioTransportConfig,
        client_identity: ClientIdentity,
    ) -> Arc<Self> {
        Arc::new(Self {
            connector,
            idle_shutdown,
            transport_config,
            client_identity,
            pool: SharedBackendPool::new(),
        })
    }

    pub fn client_identity(&self) -> &ClientIdentity {
        &self.client_identity
    }

    pub fn acquire(&self, key: CodexPoolKey) -> Arc<CodexSharedServer> {
        self.acquire_with_debug_log(key, None)
    }

    pub fn acquire_with_debug_log(
        &self,
        key: CodexPoolKey,
        debug_log_path: Option<PathBuf>,
    ) -> Arc<CodexSharedServer> {
        self.pool.acquire_or_insert_with(key, |pool_key| {
            CodexSharedServer::new(
                CodexServerConfig {
                    key: pool_key.clone(),
                    transport_config: self.transport_config,
                    idle_shutdown: self.idle_shutdown,
                    debug_log_path,
                    client_identity: self.client_identity.clone(),
                },
                Arc::clone(&self.connector),
            )
        })
    }

    pub fn pool_size(&self) -> usize {
        self.pool.len()
    }

    /// Reads Codex subscription rate limits by reusing an already-running pooled server for this
    /// provider when available, or otherwise spawning a short-lived ephemeral `codex app-server`
    /// that skips `model/list` and terminates immediately once read.
    pub async fn read_rate_limits(
        &self,
        key: CodexPoolKey,
        debug_log_path: Option<PathBuf>,
        timeout_duration: Duration,
    ) -> Result<(Option<Value>, Option<Value>), ChatError> {
        for server in self.pool.servers_for_provider(&key.provider_id) {
            if let Some(result) = server.read_rate_limits_if_running(timeout_duration).await? {
                return Ok(result);
            }
        }

        let config = CodexServerConfig {
            key,
            transport_config: self.transport_config,
            idle_shutdown: self.idle_shutdown,
            debug_log_path,
            client_identity: self.client_identity.clone(),
        };
        let connected = self.connector.connect(&config).await?;
        let (rpc, _rpc_events) = JsonRpcClient::start(connected.transport, connected.incoming_rx);

        let probe_result: Result<(Option<Value>, Option<Value>), ChatError> = async {
            rpc.request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": self.client_identity.name,
                        "version": self.client_identity.version,
                    },
                    "capabilities": {
                        "experimentalApi": true,
                        "requestAttestation": false,
                    }
                }),
                timeout_duration,
            )
            .await?;

            let _ = rpc.notify("initialized", Value::Null).await;

            let account = match rpc
                .request(
                    "account/read",
                    json!({ "refreshToken": false }),
                    timeout_duration,
                )
                .await
            {
                Ok(resp) => Some(resp),
                Err(error) if is_codex_auth_error(&error.user_message()) => {
                    Some(json!({ "account": null, "requiresOpenaiAuth": true }))
                }
                Err(_) => None,
            };

            if codex_account_skips_rate_limits(account.as_ref()) {
                return Ok((None, account));
            }

            let response = rpc
                .request("account/rateLimits/read", Value::Null, timeout_duration)
                .await?;

            Ok((Some(response), account))
        }
        .await;

        rpc.close().await;

        if let Some(process) = connected.process {
            process.terminate(DEFAULT_TERMINATE_GRACE).await;
        }

        probe_result
    }

    /// Removes and shuts down pooled servers for `provider_id` (or all servers when `None`).
    pub async fn invalidate(&self, provider_id: Option<&ProviderId>) {
        self.pool.invalidate(provider_id).await;
    }

    pub async fn shutdown(&self) {
        self.pool.shutdown().await;
    }
}

fn codex_account_skips_rate_limits(account: Option<&Value>) -> bool {
    let Some(resp) = account else {
        return false;
    };

    let account_obj = resp.get("account");

    if account_obj
        .and_then(|acc| acc.get("type"))
        .and_then(Value::as_str)
        == Some("apiKey")
    {
        return true;
    }

    account_obj.is_none_or(Value::is_null)
        && resp.get("requiresOpenaiAuth").and_then(Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_env_config_override_args_cover_all_custom_api_cases() {
        // 1. No OpenAI env overrides -> no injected -c args (preserves default ChatGPT OAuth / config.toml).
        let empty = BTreeMap::new();
        let mut host_only = BTreeMap::new();
        host_only.insert("OPENAI_API_KEY".to_string(), "sk-host".to_string());
        assert!(build_codex_env_config_override_args(&empty, &host_only, &[]).is_empty());

        // 2. Both OPENAI_BASE_URL and OPENAI_API_KEY in overrides -> synthetic provider with env_key.
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "OPENAI_BASE_URL".to_string(),
            "https://gateway.example/v1".to_string(),
        );
        overrides.insert("OPENAI_API_KEY".to_string(), "sk-custom".to_string());
        let args = build_codex_env_config_override_args(&overrides, &overrides, &[]);

        assert_eq!(
            args,
            vec![
                "-c",
                "model_provider=\"niumadev_env\"",
                "-c",
                "model_providers.niumadev_env.name=\"niumadev_env\"",
                "-c",
                "model_providers.niumadev_env.base_url=\"https://gateway.example/v1\"",
                "-c",
                "model_providers.niumadev_env.env_key=\"OPENAI_API_KEY\"",
            ]
        );

        // 3. Only OPENAI_BASE_URL overridden (e.g. Ollama) -> no env_key injected.
        let mut base_only = BTreeMap::new();
        base_only.insert(
            "OPENAI_BASE_URL".to_string(),
            "http://127.0.0.1:11434/v1".to_string(),
        );
        let ollama_args = build_codex_env_config_override_args(&base_only, &base_only, &[]);

        assert_eq!(
            ollama_args,
            vec![
                "-c",
                "model_provider=\"niumadev_env\"",
                "-c",
                "model_providers.niumadev_env.name=\"niumadev_env\"",
                "-c",
                "model_providers.niumadev_env.base_url=\"http://127.0.0.1:11434/v1\"",
            ]
        );

        // 4. Only CODEX_API_KEY overridden -> falls back to default OpenAI base_url + CODEX_API_KEY.
        let mut key_only = BTreeMap::new();
        key_only.insert("CODEX_API_KEY".to_string(), "sk-codex-only".to_string());
        let key_only_args = build_codex_env_config_override_args(&key_only, &key_only, &[]);

        assert_eq!(
            key_only_args,
            vec![
                "-c",
                "model_provider=\"niumadev_env\"",
                "-c",
                "model_providers.niumadev_env.name=\"niumadev_env\"",
                "-c",
                "model_providers.niumadev_env.base_url=\"https://api.openai.com/v1\"",
                "-c",
                "model_providers.niumadev_env.env_key=\"CODEX_API_KEY\"",
            ]
        );

        // 5. Explicit user extra_args configuring model_provider wins and suppresses injection.
        let extra = vec!["-c".to_string(), "model_provider=\"my_custom\"".to_string()];
        assert!(build_codex_env_config_override_args(&overrides, &overrides, &extra).is_empty());

        let extra_eq = vec!["--config=model_provider=\"my_custom\"".to_string()];
        assert!(build_codex_env_config_override_args(&overrides, &overrides, &extra_eq).is_empty());
    }

    #[tokio::test]
    async fn shutdown_during_bootstrap_disposes_new_process_without_leaking_router() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};
        use tokio::sync::Notify;

        struct BlockingCodexConnector {
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        impl CodexServerConnector for BlockingCodexConnector {
            fn connect(
                &self,
                _config: &CodexServerConfig,
            ) -> BoxFuture<'_, Result<ConnectedCodexServer, ChatError>> {
                let entered = Arc::clone(&self.entered);
                let release = Arc::clone(&self.release);

                Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    let (client_write, server_read) = duplex(16 * 1024);
                    let (server_write, client_read) = duplex(16 * 1024);

                    tokio::spawn(async move {
                        let mut reader = BufReader::new(server_read);
                        let mut writer = server_write;
                        let mut line = String::new();

                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                            line.clear();

                            let Some(id) = req.get("id").cloned() else {
                                continue;
                            };

                            let method = req.get("method").and_then(Value::as_str).unwrap_or("");

                            let result = match method {
                                "initialize" => json!({ "userAgent": "codex/0.1.0" }),
                                "account/read" => json!({ "account": { "type": "chatgpt" } }),
                                "model/list" => json!({ "data": [] }),
                                _ => json!({}),
                            };

                            let resp = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                            let _ = writer.write_all(format!("{resp}\n").as_bytes()).await;
                            let _ = writer.flush().await;
                        }
                    });

                    let (transport, incoming_rx) = StdioLineTransport::start(
                        client_read,
                        client_write,
                        StdioTransportConfig::default(),
                    );

                    Ok(ConnectedCodexServer {
                        transport,
                        incoming_rx,
                        process: None,
                    })
                })
            }
        }

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let connector: Arc<dyn CodexServerConnector> = Arc::new(BlockingCodexConnector {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let pool = CodexProcessPool::new(connector);

        let server = pool.acquire(CodexPoolKey {
            provider_id: ProviderId::from("codex"),
            binary_path: "codex".to_string(),
            home_path: String::new(),
            allow_bypass_permissions: false,
            extra_args: Vec::new(),
            env_overrides: BTreeMap::new(),
            unset_env: Vec::new(),
            debug_log: false,
        });
        let server_for_boot = Arc::clone(&server);

        let boot_task = tokio::spawn(async move { server_for_boot.ensure_ready().await });
        entered.notified().await;

        // Shutdown while ensure_ready is mid-connect, then release connect so handshake completes.
        server.shutdown().await;
        release.notify_one();
        let outcome = boot_task.await.expect("boot task joined");
        assert!(
            outcome.is_err(),
            "ensure_ready must fail if server was shut down during bootstrap"
        );
        assert!(server.is_disposed());
        assert!(!server.is_running());
        assert!(server.cached_account().is_none());
    }
}
