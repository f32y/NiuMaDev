pub use nmd_agent_spi::{
    ChatError, DEFAULT_COALESCE_MS, agent_client, drivers, ensure_items_diffs_precomputed, error,
    load_background_task_output_blocking, thought_level_memory,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use nmd_agent_spi::{json_rpc, managed_process, stdio_transport, view_publisher};
pub use nmd_external_sessions as external_sessions;
pub use nmd_mcp as mcp;
pub use nmd_provider_telemetry::{model_discovery, quota, usage};
pub use nmd_workspace_ops as workspace;
pub use runtime::ChatRuntime;
pub use subagent_coordinator::SubagentStreamHandle;

pub(crate) use nmd_agent_spi::{
    backend_pool, background_task_output, diff_builder, interaction_bridge, mcp_approvals,
    normalize_common, time, transcript_reducer, utils,
};
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use nmd_agent_spi::{json_rpc, managed_process, stdio_transport, view_publisher};

// Public chat runtime facade and service modules.
pub mod active_chat;
pub mod host_events;
pub mod provider_ops;
pub mod runtime;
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
pub mod metrics_tracker;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod prompt_queue;

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod acp;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod claude;
pub(crate) mod client_factory;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod codex;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod dsh;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod handoff;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod metrics_tracker;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod prompt_queue;
pub(crate) mod subagent_coordinator;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
