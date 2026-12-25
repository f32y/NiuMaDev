//! Shared test-only `AgentClient` re-exports and closure-based `AgentClientFactory` helpers.

pub use nmd_agent_core::test_support::*;

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::agent_client::{AgentClient, BoxFuture, ClientEvent, SharedAgentClient};
use crate::error::ChatError;
use crate::runtime::{AgentClientFactory, ClientSpawnRequest};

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

/// Extension building a runtime `AgentClientFactory` directly from `ScriptedAgentClientBuilder`.
pub trait ScriptedAgentFactoryExt {
    fn build_factory(self) -> (Arc<dyn AgentClientFactory>, ScriptedAgentHandle);
}

impl ScriptedAgentFactoryExt for ScriptedAgentClientBuilder {
    fn build_factory(self) -> (Arc<dyn AgentClientFactory>, ScriptedAgentHandle) {
        let (spawner, handle) = self.build_spawner();
        let factory = fn_client_factory(move |_request| Ok(spawner()));
        (factory, handle)
    }
}
