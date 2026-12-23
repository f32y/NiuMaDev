//! Shared test-only `AgentClient` defaults and closure-based `AgentClientFactory` helpers.

use std::sync::Arc;

use nmd_base::id::{BackgroundTaskId, ExternalChatId, SubagentId};
use nmd_protocol::chat::{ChatConfigOption, SubagentStopOutcome};
use nmd_storage::mcp::McpServerConfig;
use tokio::sync::mpsc;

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
