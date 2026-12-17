use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nmd_base::id::ProviderId;
use nmd_platform::ProcessTracker;
use nmd_platform::login_env::LoginShellEnv;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;
use tokio::time::sleep;

use crate::agent_client::BoxFuture;
use crate::backend_pool::{HasProviderId, PooledServer, SharedBackendPool, SubscriberLifecycle};
use crate::client_factory::ClientIdentity;
use crate::codex::normalize::{
    CODEX_BYPASS_PERMISSIONS_FLAG, CodexModelDescriptor, extract_codex_parent_thread_id,
    extract_codex_thread_id, is_codex_auth_error, parse_codex_models,
    parse_version_from_user_agent,
};
use crate::error::ChatError;
use crate::json_rpc::{
    DEFAULT_JSON_RPC_TIMEOUT, JsonRpcClient, JsonRpcEvent, JsonRpcId, JsonRpcResponder,
    PendingJsonRpcCall,
};
use crate::managed_process::{DEFAULT_TERMINATE_GRACE, ManagedProcess, ProcessLaunchSpec};
use crate::provider_ops::{apply_env_overrides_and_unsets, get_env_value, set_env_key};
use crate::stdio_transport::{StdioIncoming, StdioLineTransport, StdioTransportConfig};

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

            let resolved = LoginShellEnv::resolve_executable(binary, &env)
                .unwrap_or_else(|| PathBuf::from(binary));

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

            let (program, final_args) =
                LoginShellEnv::prepare_command_with_windows_shim(resolved, cli_args, &env);

            let (process, stdin, stdout) = ManagedProcess::spawn(&ProcessLaunchSpec {
                program,
                args: final_args,
                cwd: None,
                env,
                unset_env: cfg.key.unset_env,
                debug_log_path: cfg.debug_log_path,
            })?;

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

struct SharedServerInner {
    rpc: Option<Arc<JsonRpcClient>>,
    process: Option<ManagedProcess>,
    catalog: Option<CodexCatalog>,
    lifecycle: SubscriberLifecycle<CodexServerMessage>,
    thread_routes: HashMap<String, u64>,
    child_to_parent: HashMap<String, String>,
    router_task: Option<JoinHandle<()>>,
}

/// Shared single-process `codex app-server --stdio` connection multiplexing multiple
/// `CodexClient` chats keyed by `threadId`, with cold-start deduplication and idle teardown.
pub struct CodexSharedServer {
    config: CodexServerConfig,
    connector: Arc<dyn CodexServerConnector>,
    next_subscriber_id: AtomicU64,
    bootstrap_lock: AsyncMutex<()>,
    inner: Arc<Mutex<SharedServerInner>>,
}

impl CodexSharedServer {
    pub fn new(config: CodexServerConfig, connector: Arc<dyn CodexServerConnector>) -> Arc<Self> {
        Arc::new(Self {
            config,
            connector,
            next_subscriber_id: AtomicU64::new(1),
            bootstrap_lock: AsyncMutex::new(()),
            inner: Arc::new(Mutex::new(SharedServerInner {
                rpc: None,
                process: None,
                catalog: None,
                lifecycle: SubscriberLifecycle::new(),
                thread_routes: HashMap::new(),
                child_to_parent: HashMap::new(),
                router_task: None,
            })),
        })
    }

    pub fn allow_bypass_permissions(&self) -> bool {
        self.config.key.allow_bypass_permissions
    }

    pub fn process_tracker(&self) -> Option<ProcessTracker> {
        self.inner
            .lock()
            .process
            .as_ref()
            .and_then(ManagedProcess::process_tracker)
    }

    pub fn active_subscriber_count(&self) -> usize {
        self.inner.lock().lifecycle.subscriber_count()
    }

    pub fn is_running(&self) -> bool {
        let guard = self.inner.lock();

        guard.rpc.as_ref().is_some_and(|rpc| !rpc.is_closed())
    }

    pub fn cached_account(&self) -> Option<Value> {
        self.inner
            .lock()
            .catalog
            .as_ref()
            .and_then(|catalog| catalog.account.clone())
    }

    pub fn attach_subscriber(&self) -> (u64, mpsc::UnboundedReceiver<CodexServerMessage>) {
        let id = self.next_subscriber_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::unbounded_channel();

        self.inner.lock().lifecycle.attach(id, tx);

        (id, rx)
    }

    pub fn register_thread(&self, thread_id: String, subscriber_id: u64) {
        let mut guard = self.inner.lock();

        if guard.lifecycle.contains(subscriber_id) {
            guard.child_to_parent.remove(&thread_id);
            guard.thread_routes.insert(thread_id, subscriber_id);
        }
    }

    pub fn register_child_thread(&self, child_thread_id: String, parent_thread_id: String) {
        if child_thread_id.is_empty()
            || parent_thread_id.is_empty()
            || child_thread_id == parent_thread_id
        {
            return;
        }

        let mut guard = self.inner.lock();

        if !guard.thread_routes.contains_key(&child_thread_id) {
            guard
                .child_to_parent
                .insert(child_thread_id, parent_thread_id);
        }
    }

    pub fn unregister_thread(&self, thread_id: &str, subscriber_id: u64) {
        let mut guard = self.inner.lock();

        if guard.thread_routes.get(thread_id) == Some(&subscriber_id) {
            guard.thread_routes.remove(thread_id);

            prune_orphan_child_routes(&mut guard);
        }
    }

    pub fn detach_subscriber(self: &Arc<Self>, subscriber_id: u64) {
        let should_schedule_idle = {
            let mut guard = self.inner.lock();

            guard
                .thread_routes
                .retain(|_, &mut owner| owner != subscriber_id);

            prune_orphan_child_routes(&mut guard);

            let live = guard.rpc.is_some();

            guard.lifecycle.detach(subscriber_id, live)
        };

        if let Some(scheduled_gen) = should_schedule_idle {
            let server = Arc::clone(self);
            let delay = self.config.idle_shutdown;

            let handle = tokio::spawn(async move {
                sleep(delay).await;

                server.teardown_if_still_idle(scheduled_gen).await;
            });

            self.inner
                .lock()
                .lifecycle
                .install_idle_task(scheduled_gen, handle);
        }
    }

    /// Ensures the shared `codex app-server` is started and initialized, deduplicating
    /// concurrent startup calls so only one process is spawned per pool key.
    pub async fn ensure_ready(self: &Arc<Self>) -> Result<CodexCatalog, ChatError> {
        {
            let guard = self.inner.lock();

            if guard.lifecycle.is_disposed() {
                return Err(ChatError::not_ready(
                    "Codex shared server has been shut down",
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

            if guard.lifecycle.is_disposed() {
                return Err(ChatError::not_ready(
                    "Codex shared server has been shut down",
                ));
            }

            if let (Some(catalog), Some(rpc)) = (&guard.catalog, &guard.rpc)
                && !rpc.is_closed()
            {
                return Ok(catalog.clone());
            }
        }

        let connected = self.connector.connect(&self.config).await?;
        let (rpc, rpc_events) = JsonRpcClient::start(connected.transport, connected.incoming_rx);
        let router_task = spawn_event_router(Arc::clone(&self.inner), rpc_events);

        let init_result = rpc
            .request(
                "initialize",
                json!({
                    "clientInfo": {
                        "name": self.config.client_identity.name,
                        "version": self.config.client_identity.version,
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
                router_task.abort();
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
            router_task.abort();
            rpc.close().await;

            if let Some(process) = connected.process {
                process.terminate(DEFAULT_TERMINATE_GRACE).await;
            }

            return Ok(CodexCatalog {
                agent_version,
                models: Vec::new(),
                requires_auth: true,
                account,
            });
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

        let commit_outcome = {
            let mut guard = self.inner.lock();

            if guard.lifecycle.is_disposed() {
                Err((Some(rpc), connected.process, Some(router_task)))
            } else {
                let prev_rpc = guard.rpc.replace(rpc);
                let prev_proc = guard.process.take();
                let prev_router = guard.router_task.replace(router_task);

                guard.process = connected.process;
                guard.catalog = Some(catalog.clone());

                Ok((prev_rpc, prev_proc, prev_router))
            }
        };

        let (disposed, (old_rpc, old_process, old_router)) = match commit_outcome {
            Ok(old) => (false, old),
            Err(new_resources) => (true, new_resources),
        };

        if let Some(handle) = old_router {
            handle.abort();
        }

        if let Some(prev) = old_rpc {
            prev.close().await;
        }

        if let Some(prev_proc) = old_process {
            prev_proc.terminate(DEFAULT_TERMINATE_GRACE).await;
        }

        if disposed {
            return Err(ChatError::not_ready(
                "Codex shared server has been shut down",
            ));
        }

        Ok(catalog)
    }

    pub async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<Value, ChatError> {
        self.ensure_ready().await?;

        let rpc = self
            .inner
            .lock()
            .rpc
            .clone()
            .ok_or_else(|| ChatError::not_ready("Codex app-server is not running"))?;

        rpc.request(method, params, DEFAULT_JSON_RPC_TIMEOUT).await
    }

    pub async fn enqueue_request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
    ) -> Result<PendingJsonRpcCall, ChatError> {
        self.ensure_ready().await?;

        let rpc = self
            .inner
            .lock()
            .rpc
            .clone()
            .ok_or_else(|| ChatError::not_ready("Codex app-server is not running"))?;

        rpc.enqueue_request(method, params, DEFAULT_JSON_RPC_TIMEOUT)
    }

    /// Reads Codex account rate limits from an already-running shared server without starting
    /// a new pooled process. Returns `Ok(None)` when the server is not currently running.
    pub async fn read_rate_limits_if_running(
        &self,
        timeout_duration: Duration,
    ) -> Result<Option<(Option<Value>, Option<Value>)>, ChatError> {
        let (rpc, cached_account) = {
            let guard = self.inner.lock();

            let Some(rpc) = guard.rpc.clone().filter(|client| !client.is_closed()) else {
                return Ok(None);
            };

            let account = guard.catalog.as_ref().and_then(|c| c.account.clone());

            (rpc, account)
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
        let (rpc, process, idle_task, router_task) = {
            let mut guard = self.inner.lock();

            guard.catalog = None;

            guard.thread_routes.clear();
            guard.child_to_parent.clear();

            let idle_task =
                guard
                    .lifecycle
                    .dispose_and_notify(|| CodexServerMessage::ServerClosed {
                        reason: "Codex shared server shut down".to_string(),
                    });

            (
                guard.rpc.take(),
                guard.process.take(),
                idle_task,
                guard.router_task.take(),
            )
        };

        if let Some(handle) = idle_task {
            handle.abort();
        }

        if let Some(handle) = router_task {
            handle.abort();
        }

        if let Some(client) = rpc {
            client.close().await;
        }

        if let Some(proc_handle) = process {
            proc_handle.terminate(DEFAULT_TERMINATE_GRACE).await;
        }
    }

    async fn teardown_if_still_idle(&self, expected_gen: u64) {
        let (rpc, process, router_task) = {
            let mut guard = self.inner.lock();

            if !guard.lifecycle.begin_idle_teardown(expected_gen) {
                return;
            }

            guard.catalog = None;

            guard.thread_routes.clear();
            guard.child_to_parent.clear();

            (
                guard.rpc.take(),
                guard.process.take(),
                guard.router_task.take(),
            )
        };

        if let Some(handle) = router_task {
            handle.abort();
        }

        if let Some(client) = rpc {
            client.close().await;
        }

        if let Some(proc_handle) = process {
            proc_handle.terminate(DEFAULT_TERMINATE_GRACE).await;
        }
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

fn resolve_subscriber_for_thread(guard: &SharedServerInner, thread_id: &str) -> Option<u64> {
    let mut current = thread_id;

    for _ in 0..16 {
        if let Some(&sub_id) = guard.thread_routes.get(current) {
            return Some(sub_id);
        }

        let Some(parent) = guard.child_to_parent.get(current) else {
            break;
        };

        current = parent.as_str();
    }

    None
}

fn prune_orphan_child_routes(guard: &mut SharedServerInner) {
    let valid_children: Vec<String> = guard
        .child_to_parent
        .keys()
        .filter(|child| resolve_subscriber_for_thread(guard, child).is_some())
        .cloned()
        .collect();

    guard
        .child_to_parent
        .retain(|child, _| valid_children.iter().any(|keep| keep == child));
}

fn spawn_event_router(
    inner: Arc<Mutex<SharedServerInner>>,
    mut rpc_events: mpsc::UnboundedReceiver<JsonRpcEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(event) = rpc_events.recv().await {
            match event {
                JsonRpcEvent::Notification { method, params } => {
                    let thread_id = extract_codex_thread_id(&params);

                    if let Some(tid) = thread_id.as_deref() {
                        let target = {
                            let mut guard = inner.lock();

                            if method == "thread/started"
                                && resolve_subscriber_for_thread(&guard, tid).is_none()
                                && let Some(parent_id) = extract_codex_parent_thread_id(&params)
                                && parent_id != tid
                                && resolve_subscriber_for_thread(&guard, &parent_id).is_some()
                            {
                                guard.child_to_parent.insert(tid.to_string(), parent_id);
                            }

                            resolve_subscriber_for_thread(&guard, tid)
                                .and_then(|sub_id| guard.lifecycle.sender(sub_id))
                        };

                        if let Some(tx) = target {
                            let _ = tx.send(CodexServerMessage::Notification {
                                method,
                                params,
                                thread_id,
                            });
                        }
                    } else if method == "account/rateLimits/updated" {
                        if let Some(tx) =
                            inner.lock().lifecycle.senders_snapshot().into_iter().next()
                        {
                            let _ = tx.send(CodexServerMessage::Notification {
                                method,
                                params,
                                thread_id: None,
                            });
                        }
                    } else if method == "error" {
                        let targets = inner.lock().lifecycle.senders_snapshot();

                        for tx in targets {
                            let _ = tx.send(CodexServerMessage::Notification {
                                method: method.clone(),
                                params: params.clone(),
                                thread_id: None,
                            });
                        }
                    }
                }
                JsonRpcEvent::ServerRequest {
                    id,
                    method,
                    params,
                    responder,
                } => {
                    let thread_id = extract_codex_thread_id(&params);

                    let target = {
                        let mut guard = inner.lock();

                        let direct = thread_id
                            .as_deref()
                            .and_then(|tid| resolve_subscriber_for_thread(&guard, tid));

                        let resolved = direct.or_else(|| {
                            let parent_id = extract_codex_parent_thread_id(&params)?;
                            let owner = resolve_subscriber_for_thread(&guard, &parent_id)?;

                            if let Some(tid) = thread_id.as_deref()
                                && tid != parent_id
                            {
                                guard.child_to_parent.insert(tid.to_string(), parent_id);
                            }

                            Some(owner)
                        });

                        resolved.and_then(|sub_id| guard.lifecycle.sender(sub_id))
                    };

                    if let Some(tx) = target {
                        let _ = tx.send(CodexServerMessage::ServerRequest {
                            id,
                            method,
                            params,
                            thread_id,
                            responder,
                        });
                    } else {
                        let _ = responder
                            .respond_error(-32001, "Target Codex thread is not subscribed");
                    }
                }
                JsonRpcEvent::Closed { reason } => {
                    let (targets, old_process) = {
                        let mut guard = inner.lock();

                        guard.rpc = None;
                        guard.catalog = None;

                        guard.thread_routes.clear();
                        guard.child_to_parent.clear();

                        let subscribers = guard.lifecycle.senders_snapshot();

                        (subscribers, guard.process.take())
                    };

                    if let Some(proc_handle) = old_process {
                        proc_handle.terminate(DEFAULT_TERMINATE_GRACE).await;
                    }

                    for tx in targets {
                        let _ = tx.send(CodexServerMessage::ServerClosed {
                            reason: reason.clone(),
                        });
                    }

                    break;
                }
            }
        }
    })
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

        // 3. Endpoint-only (keyless local proxy) -> omits env_key so auth stays None.
        let mut endpoint_only = BTreeMap::new();

        endpoint_only.insert(
            "OPENAI_BASE_URL".to_string(),
            "http://127.0.0.1:11434/v1".to_string(),
        );

        let keyless_args =
            build_codex_env_config_override_args(&endpoint_only, &endpoint_only, &[]);

        assert!(
            keyless_args
                .iter()
                .any(|a| a.contains("base_url=\"http://127.0.0.1:11434/v1\""))
        );
        assert!(!keyless_args.iter().any(|a| a.contains(".env_key=")));

        // 4. CODEX_API_KEY without OPENAI_BASE_URL -> defaults to official OpenAI base_url + env_key="CODEX_API_KEY".
        let mut codex_key_only = BTreeMap::new();

        codex_key_only.insert("CODEX_API_KEY".to_string(), "sk-codex".to_string());

        let codex_key_args =
            build_codex_env_config_override_args(&codex_key_only, &codex_key_only, &[]);

        assert!(
            codex_key_args
                .iter()
                .any(|a| a.contains("base_url=\"https://api.openai.com/v1\""))
        );
        assert!(
            codex_key_args
                .iter()
                .any(|a| a.contains("env_key=\"CODEX_API_KEY\""))
        );

        // 5. Explicit model_provider in extra_args -> skipped so user's TOML provider wins.
        assert!(
            build_codex_env_config_override_args(
                &overrides,
                &overrides,
                &["-c".to_string(), "model_provider=magnitude".to_string()]
            )
            .is_empty()
        );
        assert!(
            build_codex_env_config_override_args(
                &overrides,
                &overrides,
                &["--config=model_provider=\"custom\"".to_string()]
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn codex_shared_server_shutdown_during_bootstrap_disposes_new_process() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex, split};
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
                    let (client_io, server_io) = duplex(64 * 1024);
                    let (client_read, client_write) = split(client_io);

                    let (server_read, mut server_write) = split(server_io);

                    // Spawn fake Codex server replying to initialize, account/read, model/list.
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(server_read).lines();

                        while let Ok(Some(line)) = lines.next_line().await {
                            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };

                            let Some(id) = msg.get("id").cloned() else {
                                continue;
                            };

                            let method = msg
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or_default();

                            let result = match method {
                                "initialize" => json!({ "userAgent": "codex/1.0.0" }),
                                "account/read" => json!({
                                    "requiresOpenaiAuth": false,
                                    "account": { "id": "acct-1" }
                                }),
                                "model/list" => json!({ "data": [] }),
                                _ => json!({}),
                            };

                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": result,
                            })
                            .to_string();

                            if server_write
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .is_err()
                            {
                                break;
                            }

                            let _ = server_write.flush().await;
                        }
                    });

                    entered.notify_one();
                    release.notified().await;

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

        let guard = server.inner.lock();

        assert!(guard.lifecycle.is_disposed());
        assert!(guard.rpc.is_none());
        assert!(guard.catalog.is_none());
        assert!(guard.router_task.is_none());
    }
}
