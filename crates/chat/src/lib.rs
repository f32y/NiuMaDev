pub use background_task_output::load_background_task_output_blocking;
pub use diff_builder::ensure_items_diffs_precomputed;
pub use error::ChatError;
pub use runtime::ChatRuntime;
pub use subagent_coordinator::SubagentStreamHandle;
pub use view_publisher::DEFAULT_COALESCE_MS;

// Public chat runtime facade and service modules.
pub mod active_chat;
pub mod agent_client;
pub mod builtin_mcp;
pub mod drivers;
pub mod error;
pub mod external_sessions;
pub mod host_events;
pub mod model_discovery;
pub mod provider_ops;
pub mod quota;
pub mod runtime;
pub mod shared_mcp;
pub mod thought_level_memory;
pub mod usage;
pub mod workspace;
// Internal drivers and transport layers exposed only for integration tests (`test-support`).
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod acp;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod claude;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod codex;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod dsh;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod handoff;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod json_rpc;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod managed_process;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod metrics_tracker;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod prompt_queue;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod stdio_transport;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod view_publisher;

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod acp;
pub(crate) mod backend_pool;
pub(crate) mod background_task_output;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod claude;
pub(crate) mod client_factory;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod codex;
pub(crate) mod diff_builder;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod dsh;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod handoff;
pub(crate) mod interaction_bridge;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod json_rpc;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod managed_process;
pub(crate) mod mcp_approvals;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod metrics_tracker;
pub(crate) mod normalize_common;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod prompt_queue;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod stdio_transport;
pub(crate) mod subagent_coordinator;
pub(crate) mod time;
pub(crate) mod transcript_reducer;
pub(crate) mod utils;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod view_publisher;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
