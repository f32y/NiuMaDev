//! Shared test-only `AgentClient` defaults and closure-based `AgentClientFactory` helpers.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use nmd_base::id::{BackgroundTaskId, ExternalChatId, SubagentId};
use nmd_protocol::chat::{ChatConfigOption, SlashCommand, SubagentStopOutcome};
use nmd_storage::mcp::McpServerConfig;
use parking_lot::Mutex;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

use crate::agent_client::{
    AgentClient, BoxFuture, ChatSessionStart, ClientCapabilities, ClientEvent, InitializeOutcome,
    ListedExternalChat, LoadedSubagentHistory, PromptOutcome, PromptStopReason, PromptSubmission,
    RewindChatOutcome, RewindChatRequest, SharedAgentClient, SteerOutcome,
};
use crate::error::ChatError;
use crate::runtime::{AgentClientFactory, ClientSpawnRequest};

/// Convenience constructor for a bare `ChatSessionStart` with no config options or commands.
pub fn bare_session_start(external_chat_id: impl Into<ExternalChatId>) -> ChatSessionStart {
    ChatSessionStart {
        external_chat_id: external_chat_id.into(),
        config_options: Vec::new(),
        commands: Vec::new(),
    }
}

/// Convenience `AgentClient` trait with sensible defaults for every method so test mocks only
/// override the behavior under test.
pub trait TestAgentClient: Send + Sync {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        Box::pin(async {
            Ok(InitializeOutcome {
                agent_name: Some("Mock".to_string()),
                agent_version: Some("1.0".to_string()),
                capabilities: ClientCapabilities {
                    supports_load: true,
                    supports_resume: true,
                    ..ClientCapabilities::default()
                },
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async { Ok(bare_session_start("mock-chat")) })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move { Ok(bare_session_start(external_chat_id)) })
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        self.load_chat(external_chat_id, cwd, additional_dirs, mcp_servers)
    }

    fn fork_chat(
        &self,
        source_external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        Box::pin(async move { Ok(bare_session_start(source_external_chat_id)) })
    }

    fn list_chats(
        &self,
        _cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        Box::pin(async {
            Ok(PromptOutcome {
                stop_reason: PromptStopReason::EndTurn,
                usage: None,
            })
        })
    }

    fn steer_turn(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
        Box::pin(async { Ok(SteerOutcome::Unsupported) })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        _mode_id: String,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        Box::pin(async { Ok(()) })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        _config_id: String,
        _value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn rewind_chat(
        &self,
        _request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, ChatError>> {
        Box::pin(async {
            Err(ChatError::invalid_request(
                "Native rewind is not supported by this provider",
            ))
        })
    }

    fn stop_subagent(
        &self,
        _external_chat_id: ExternalChatId,
        _subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        Box::pin(async { Ok(SubagentStopOutcome::Unsupported) })
    }

    fn stop_background_task(
        &self,
        _external_chat_id: ExternalChatId,
        _task_id: BackgroundTaskId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        Box::pin(async { Ok(SubagentStopOutcome::Unsupported) })
    }

    fn load_subagent_history(
        &self,
        _external_chat_id: ExternalChatId,
        _subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        Box::pin(async { Ok(None) })
    }

    fn poll_background_work(&self, _external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn rename_session(
        &self,
        _external_chat_id: ExternalChatId,
        _title: String,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl<T: TestAgentClient> AgentClient for T {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        TestAgentClient::initialize(self)
    }

    fn start_chat(
        &self,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        TestAgentClient::start_chat(self, cwd, additional_dirs, mcp_servers)
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        TestAgentClient::load_chat(self, external_chat_id, cwd, additional_dirs, mcp_servers)
    }

    fn resume_chat(
        &self,
        external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        TestAgentClient::resume_chat(self, external_chat_id, cwd, additional_dirs, mcp_servers)
    }

    fn fork_chat(
        &self,
        source_external_chat_id: ExternalChatId,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        TestAgentClient::fork_chat(
            self,
            source_external_chat_id,
            cwd,
            additional_dirs,
            mcp_servers,
        )
    }

    fn list_chats(
        &self,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>> {
        TestAgentClient::list_chats(self, cwd)
    }

    fn send_prompt(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        TestAgentClient::send_prompt(self, external_chat_id, submission)
    }

    fn steer_turn(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
        TestAgentClient::steer_turn(self, external_chat_id, submission)
    }

    fn cancel_turn(
        &self,
        external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        TestAgentClient::cancel_turn(self, external_chat_id)
    }

    fn set_mode(
        &self,
        external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        TestAgentClient::set_mode(self, external_chat_id, mode_id)
    }

    fn set_config_option(
        &self,
        external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
        TestAgentClient::set_config_option(self, external_chat_id, config_id, value)
    }

    fn rewind_chat(
        &self,
        request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, ChatError>> {
        TestAgentClient::rewind_chat(self, request)
    }

    fn stop_subagent(
        &self,
        external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        TestAgentClient::stop_subagent(self, external_chat_id, subagent_id)
    }

    fn stop_background_task(
        &self,
        external_chat_id: ExternalChatId,
        task_id: BackgroundTaskId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        TestAgentClient::stop_background_task(self, external_chat_id, task_id)
    }

    fn load_subagent_history(
        &self,
        external_chat_id: ExternalChatId,
        subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        TestAgentClient::load_subagent_history(self, external_chat_id, subagent_id)
    }

    fn poll_background_work(&self, external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
        TestAgentClient::poll_background_work(self, external_chat_id)
    }

    fn rename_session(&self, external_chat_id: ExternalChatId, title: String) -> BoxFuture<'_, ()> {
        TestAgentClient::rename_session(self, external_chat_id, title)
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        TestAgentClient::close(self)
    }
}

/// Closure-backed `AgentClientFactory` replacing per-test `*Factory` boilerplate structs.
pub struct FnClientFactory<F>(pub F);

impl<F> AgentClientFactory for FnClientFactory<F>
where
    F: Fn(
            ClientSpawnRequest,
        ) -> Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>
        + Send
        + Sync,
{
    fn spawn_client(
        &self,
        request: ClientSpawnRequest,
    ) -> BoxFuture<'_, Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>>
    {
        let result = (self.0)(request);
        Box::pin(async move { result })
    }
}

/// Builds an `Arc<dyn AgentClientFactory>` from a closure receiving `ClientSpawnRequest`.
pub fn fn_client_factory<F>(f: F) -> Arc<dyn AgentClientFactory>
where
    F: Fn(
            ClientSpawnRequest,
        ) -> Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>
        + Send
        + Sync
        + 'static,
{
    Arc::new(FnClientFactory(f))
}

/// Builds an `Arc<dyn AgentClientFactory>` that creates an unbounded `ClientEvent` channel per
/// spawn and constructs a client from its sender.
pub fn simple_client_factory<C, F>(f: F) -> Arc<dyn AgentClientFactory>
where
    C: AgentClient + 'static,
    F: Fn(mpsc::UnboundedSender<ClientEvent>) -> C + Send + Sync + 'static,
{
    fn_client_factory(move |_request| {
        let (tx, rx) = mpsc::unbounded_channel();
        Ok((Arc::new(f(tx)) as SharedAgentClient, rx))
    })
}

type DefaultTurnFn = Arc<dyn Fn(PromptSubmission) -> TurnScript + Send + Sync>;

type SteerHandlerFn = Arc<dyn Fn(PromptSubmission) -> SteerOutcome + Send + Sync>;

type CustomTurnFn = Arc<
    dyn Fn(
            PromptSubmission,
            &mpsc::UnboundedSender<ClientEvent>,
        ) -> BoxFuture<'static, Result<PromptOutcome, ChatError>>
        + Send
        + Sync,
>;

/// Synchronous control latch returned by `TurnScript::HoldUntilLatch` so tests can
/// deterministically inspect mid-turn state and release or fail a prompt without sleep polling.
pub struct TurnLatch {
    submission: PromptSubmission,
    release_tx: oneshot::Sender<Result<PromptOutcome, ChatError>>,
    cancelled: Arc<AtomicBool>,
}

impl TurnLatch {
    pub fn submission(&self) -> &PromptSubmission {
        &self.submission
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn release(self, outcome: PromptOutcome) {
        let _ = self.release_tx.send(Ok(outcome));
    }

    pub fn end_turn(self) {
        self.release(PromptOutcome {
            stop_reason: PromptStopReason::EndTurn,
            usage: None,
        });
    }

    pub fn cancel(self) {
        self.release(PromptOutcome {
            stop_reason: PromptStopReason::Cancelled,
            usage: None,
        });
    }

    pub fn fail(self, error: ChatError) {
        let _ = self.release_tx.send(Err(error));
    }
}

/// Declarative per-turn behavior executed by [`ScriptedAgentClient`].
pub enum TurnScript {
    Reply(String),
    EmitAndFinish(Vec<ClientEvent>, PromptOutcome),
    HoldUntilLatch { on_start: Vec<ClientEvent> },
    Fail(ChatError),
    Custom(CustomTurnFn),
}

struct ScriptedAgentState {
    capabilities: ClientCapabilities,
    external_chat_id: ExternalChatId,
    config_options: Vec<ChatConfigOption>,
    commands: Vec<SlashCommand>,
    turn_queue: Mutex<VecDeque<TurnScript>>,
    default_turn: Option<DefaultTurnFn>,
    steer_handler: Option<SteerHandlerFn>,
    event_tx: Mutex<Option<mpsc::UnboundedSender<ClientEvent>>>,
    latch_tx: mpsc::UnboundedSender<TurnLatch>,
    latch_rx: AsyncMutex<mpsc::UnboundedReceiver<TurnLatch>>,
    active_cancel: Mutex<Option<Arc<AtomicBool>>>,
    cancel_count: AtomicUsize,
    prompts: Mutex<Vec<PromptSubmission>>,
    steers: Mutex<Vec<PromptSubmission>>,
    config_calls: Mutex<Vec<(String, String)>>,
    modes: Mutex<Vec<String>>,
    renames: Mutex<Vec<String>>,
}

/// Test handle paired with [`ScriptedAgentClient`] for pushing live events, awaiting turn latches,
/// and asserting recorded protocol calls.
#[derive(Clone)]
pub struct ScriptedAgentHandle {
    state: Arc<ScriptedAgentState>,
}

impl ScriptedAgentHandle {
    pub fn emit(&self, event: ClientEvent) {
        if let Some(tx) = self.state.event_tx.lock().as_ref() {
            let _ = tx.send(event);
        }
    }

    pub fn push_turn(&self, script: TurnScript) {
        self.state.turn_queue.lock().push_back(script);
    }

    pub async fn next_latch(&self) -> TurnLatch {
        self.state
            .latch_rx
            .lock()
            .await
            .recv()
            .await
            .expect("scripted agent latch channel closed unexpectedly")
    }

    pub fn recorded_prompts(&self) -> Vec<PromptSubmission> {
        self.state.prompts.lock().clone()
    }

    pub fn recorded_steers(&self) -> Vec<PromptSubmission> {
        self.state.steers.lock().clone()
    }

    pub fn recorded_config_calls(&self) -> Vec<(String, String)> {
        self.state.config_calls.lock().clone()
    }

    pub fn recorded_modes(&self) -> Vec<String> {
        self.state.modes.lock().clone()
    }

    pub fn recorded_renames(&self) -> Vec<String> {
        self.state.renames.lock().clone()
    }

    pub fn cancel_count(&self) -> usize {
        self.state.cancel_count.load(Ordering::Acquire)
    }
}

/// Declarative builder for [`ScriptedAgentClient`].
pub struct ScriptedAgentClientBuilder {
    capabilities: ClientCapabilities,
    external_chat_id: ExternalChatId,
    config_options: Vec<ChatConfigOption>,
    commands: Vec<SlashCommand>,
    turns: VecDeque<TurnScript>,
    default_turn: Option<DefaultTurnFn>,
    steer_handler: Option<SteerHandlerFn>,
}

impl Default for ScriptedAgentClientBuilder {
    fn default() -> Self {
        Self {
            capabilities: ClientCapabilities {
                supports_load: true,
                supports_resume: true,
                ..ClientCapabilities::default()
            },
            external_chat_id: ExternalChatId::from("scripted-chat"),
            config_options: Vec::new(),
            commands: Vec::new(),
            turns: VecDeque::new(),
            default_turn: None,
            steer_handler: None,
        }
    }
}

impl ScriptedAgentClientBuilder {
    pub fn capabilities(mut self, capabilities: ClientCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn external_chat_id(mut self, id: impl Into<ExternalChatId>) -> Self {
        self.external_chat_id = id.into();
        self
    }

    pub fn config_options(mut self, options: Vec<ChatConfigOption>) -> Self {
        self.config_options = options;
        self
    }

    pub fn commands(mut self, commands: Vec<SlashCommand>) -> Self {
        self.commands = commands;
        self
    }

    pub fn on_next_turn(mut self, script: TurnScript) -> Self {
        self.turns.push_back(script);
        self
    }

    pub fn default_turn<F>(mut self, f: F) -> Self
    where
        F: Fn(PromptSubmission) -> TurnScript + Send + Sync + 'static,
    {
        self.default_turn = Some(Arc::new(f));
        self
    }

    pub fn on_steer<F>(mut self, f: F) -> Self
    where
        F: Fn(PromptSubmission) -> SteerOutcome + Send + Sync + 'static,
    {
        self.steer_handler = Some(Arc::new(f));
        self
    }

    fn build_state(self) -> Arc<ScriptedAgentState> {
        let (latch_tx, latch_rx) = mpsc::unbounded_channel();

        Arc::new(ScriptedAgentState {
            capabilities: self.capabilities,
            external_chat_id: self.external_chat_id,
            config_options: self.config_options,
            commands: self.commands,
            turn_queue: Mutex::new(self.turns),
            default_turn: self.default_turn,
            steer_handler: self.steer_handler,
            event_tx: Mutex::new(None),
            latch_tx,
            latch_rx: AsyncMutex::new(latch_rx),
            active_cancel: Mutex::new(None),
            cancel_count: AtomicUsize::new(0),
            prompts: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            config_calls: Mutex::new(Vec::new()),
            modes: Mutex::new(Vec::new()),
            renames: Mutex::new(Vec::new()),
        })
    }

    pub fn build(
        self,
    ) -> (
        ScriptedAgentClient,
        mpsc::UnboundedReceiver<ClientEvent>,
        ScriptedAgentHandle,
    ) {
        let state = self.build_state();
        let (tx, rx) = mpsc::unbounded_channel();
        *state.event_tx.lock() = Some(tx);
        let handle = ScriptedAgentHandle {
            state: Arc::clone(&state),
        };

        (ScriptedAgentClient { state }, rx, handle)
    }

    pub fn build_factory(self) -> (Arc<dyn AgentClientFactory>, ScriptedAgentHandle) {
        let state = self.build_state();
        let handle = ScriptedAgentHandle {
            state: Arc::clone(&state),
        };

        let factory = fn_client_factory(move |_request| {
            let (tx, rx) = mpsc::unbounded_channel();
            *state.event_tx.lock() = Some(tx);
            let client = ScriptedAgentClient {
                state: Arc::clone(&state),
            };
            Ok((Arc::new(client) as SharedAgentClient, rx))
        });

        (factory, handle)
    }
}

/// Reusable programmable `AgentClient` replacing one-off per-test mock structs.
pub struct ScriptedAgentClient {
    state: Arc<ScriptedAgentState>,
}

impl ScriptedAgentClient {
    pub fn builder() -> ScriptedAgentClientBuilder {
        ScriptedAgentClientBuilder::default()
    }

    fn emit_event(&self, event: ClientEvent) {
        if let Some(tx) = self.state.event_tx.lock().as_ref() {
            let _ = tx.send(event);
        }
    }

    fn session_start(&self, external_chat_id: ExternalChatId) -> ChatSessionStart {
        ChatSessionStart {
            external_chat_id,
            config_options: self.state.config_options.clone(),
            commands: self.state.commands.clone(),
        }
    }
}

impl TestAgentClient for ScriptedAgentClient {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>> {
        let capabilities = self.state.capabilities.clone();

        Box::pin(async move {
            Ok(InitializeOutcome {
                agent_name: Some("ScriptedMock".to_string()),
                agent_version: Some("1.0".to_string()),
                capabilities,
            })
        })
    }

    fn start_chat(
        &self,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        let start = self.session_start(self.state.external_chat_id.clone());
        Box::pin(async move { Ok(start) })
    }

    fn load_chat(
        &self,
        external_chat_id: ExternalChatId,
        _cwd: String,
        _additional_dirs: Vec<String>,
        _mcp_servers: Vec<McpServerConfig>,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
        let start = self.session_start(external_chat_id);
        Box::pin(async move { Ok(start) })
    }

    fn send_prompt(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
        self.state.prompts.lock().push(submission.clone());

        let script = self.state.turn_queue.lock().pop_front().or_else(|| {
            self.state
                .default_turn
                .as_ref()
                .map(|factory| factory(submission.clone()))
        });

        match script {
            None => Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            }),
            Some(TurnScript::Reply(text)) => {
                self.emit_event(ClientEvent::AssistantTextDelta { delta: text });

                Box::pin(async {
                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                })
            }
            Some(TurnScript::EmitAndFinish(events, outcome)) => {
                for event in events {
                    self.emit_event(event);
                }
                Box::pin(async move { Ok(outcome) })
            }
            Some(TurnScript::Fail(err)) => Box::pin(async move { Err(err) }),
            Some(TurnScript::HoldUntilLatch { on_start }) => {
                for event in on_start {
                    self.emit_event(event);
                }

                let cancelled = Arc::new(AtomicBool::new(false));
                *self.state.active_cancel.lock() = Some(Arc::clone(&cancelled));
                let (release_tx, release_rx) = oneshot::channel();

                let _ = self.state.latch_tx.send(TurnLatch {
                    submission,
                    release_tx,
                    cancelled: Arc::clone(&cancelled),
                });

                let state = Arc::clone(&self.state);

                Box::pin(async move {
                    let result = release_rx.await.unwrap_or_else(|_| {
                        Ok(PromptOutcome {
                            stop_reason: if cancelled.load(Ordering::Acquire) {
                                PromptStopReason::Cancelled
                            } else {
                                PromptStopReason::EndTurn
                            },
                            usage: None,
                        })
                    });

                    *state.active_cancel.lock() = None;

                    result
                })
            }
            Some(TurnScript::Custom(handler)) => {
                let tx = self.state.event_tx.lock().clone();

                if let Some(tx) = tx {
                    handler(submission, &tx)
                } else {
                    Box::pin(async {
                        Err(ChatError::internal("scripted client event channel missing"))
                    })
                }
            }
        }
    }

    fn steer_turn(
        &self,
        _external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
        self.state.steers.lock().push(submission.clone());

        let outcome = self
            .state
            .steer_handler
            .as_ref()
            .map_or(SteerOutcome::Unsupported, |handler| handler(submission));

        Box::pin(async move { Ok(outcome) })
    }

    fn cancel_turn(
        &self,
        _external_chat_id: ExternalChatId,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        self.state.cancel_count.fetch_add(1, Ordering::AcqRel);
        if let Some(flag) = self.state.active_cancel.lock().as_ref() {
            flag.store(true, Ordering::Release);
        }
        Box::pin(async { Ok(()) })
    }

    fn set_mode(
        &self,
        _external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), ChatError>> {
        self.state.modes.lock().push(mode_id);
        Box::pin(async { Ok(()) })
    }

    fn set_config_option(
        &self,
        _external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
        self.state.config_calls.lock().push((config_id, value));
        let options = self.state.config_options.clone();
        Box::pin(async move { Ok(options) })
    }

    fn rename_session(
        &self,
        _external_chat_id: ExternalChatId,
        title: String,
    ) -> BoxFuture<'_, ()> {
        self.state.renames.lock().push(title);
        Box::pin(async {})
    }
}
