pub use nmd_agent_core::diff_builder::build_precomputed_tool_diff;
pub use nmd_agent_core::{
    ChatError, DEFAULT_COALESCE_MS, agent_client, background_task_output_preview_snapshot,
    ensure_items_diffs_precomputed, error, harness, host_events,
    load_background_task_output_blocking, load_background_task_output_with_registry,
    thought_level_memory,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use nmd_agent_core::{json_rpc, managed_process, stdio_transport, view_publisher};
pub use nmd_mcp as mcp;
pub use runtime::ChatRuntime;
pub use subagent_coordinator::SubagentStreamHandle;

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use nmd_agent_core::view_publisher;
pub(crate) use nmd_agent_core::{
    background_task_output, diff_builder, mcp_approvals, time, transcript_reducer,
};

// Public chat runtime facade and service modules.
pub mod active_chat;
pub mod external_sessions;
pub mod model_discovery;
pub mod provider_ops;
pub mod quota;
pub mod runtime;
pub mod usage;
pub mod workspace;
// Internal orchestrator helpers exposed only for integration tests (`test-support`).
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod handoff;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod metrics_tracker;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod prompt_queue;

pub(crate) mod client_factory;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod handoff;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod metrics_tracker;
pub(crate) mod probe_actor;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod prompt_queue;
pub(crate) mod subagent_coordinator;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
