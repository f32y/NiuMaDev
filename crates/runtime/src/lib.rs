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
pub mod error;
pub mod external_sessions;
pub mod host_events;
pub mod login_env;
pub mod provider_ops;
pub mod thought_level_memory;
pub mod workspace;
// Internal drivers and transport layers exposed only for integration tests under `tests/`.
#[doc(hidden)]
pub mod acp;
#[doc(hidden)]
pub mod claude;
#[doc(hidden)]
pub mod codex;
#[doc(hidden)]
pub mod dsh;
#[doc(hidden)]
pub mod handoff;
#[doc(hidden)]
pub mod json_rpc;
#[doc(hidden)]
pub mod managed_process;
#[doc(hidden)]
pub mod metrics_tracker;
#[doc(hidden)]
pub mod prompt_queue;
#[doc(hidden)]
pub mod stdio_transport;
#[doc(hidden)]
pub mod view_publisher;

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
