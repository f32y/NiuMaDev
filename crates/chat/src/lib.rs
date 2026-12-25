#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use nmd_agent_backends::{acp, claude, codex, dsh};
pub use nmd_agent_core::{
    ChatError, DEFAULT_COALESCE_MS, agent_client, drivers, ensure_items_diffs_precomputed, error,
    load_background_task_output_blocking, thought_level_memory,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use nmd_agent_core::{json_rpc, managed_process, stdio_transport, view_publisher};
pub use nmd_mcp as mcp;
pub use runtime::ChatRuntime;
pub use subagent_coordinator::SubagentStreamHandle;

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use nmd_agent_backends::{acp, claude, codex, dsh};
pub(crate) use nmd_agent_core::{
    background_task_output, diff_builder, mcp_approvals, normalize_common, time, transcript_reducer,
};
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use nmd_agent_core::{stdio_transport, view_publisher};

// Public chat runtime facade and service modules.
pub mod active_chat;
pub mod external_sessions;
pub mod host_events;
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
