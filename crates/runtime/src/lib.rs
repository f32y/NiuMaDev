pub use app_runtime::AppRuntime;
pub use background_task_output::load_background_task_output_blocking;
pub use error::RuntimeError;
pub use subagent_coordinator::SubagentStreamHandle;
pub use view_publisher::DEFAULT_COALESCE_MS;

// Public runtime facade and service modules.
pub mod active_chat;
pub mod agent_client;
pub mod app_runtime;
pub mod builtin_mcp;
pub mod drivers;
pub mod error;
pub mod external_sessions;
pub mod host_events;
pub mod provider_ops;
pub mod thought_level_memory;
pub mod workspace;
// Internal drivers and transport layers exposed only for integration tests (`test-support`).
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod acp;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod acp;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod claude;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod claude;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod codex;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod codex;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod dsh;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod dsh;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod handoff;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod handoff;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod json_rpc;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod json_rpc;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod managed_process;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod managed_process;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod metrics_tracker;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod metrics_tracker;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod prompt_queue;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod prompt_queue;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod stdio_transport;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod stdio_transport;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod view_publisher;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod view_publisher;

pub(crate) mod backend_pool;
pub(crate) mod background_task_output;
pub(crate) mod client_factory;
pub(crate) mod diff_builder;
pub(crate) mod interaction_bridge;
pub(crate) mod mcp_approvals;
pub(crate) mod normalize_common;
pub(crate) mod subagent_coordinator;
pub(crate) mod time;
pub(crate) mod transcript_reducer;
pub(crate) mod utils;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
