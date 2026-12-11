pub use app_runtime::AppRuntime;
pub use background_task_output::load_background_task_output_blocking;
pub use error::RuntimeError;

// Public runtime facade and service modules.
pub mod active_chat;
pub mod agent_client;
pub mod app_runtime;
pub mod builtin_mcp;
pub mod error;
pub mod external_sessions;
pub mod host_events;
pub mod login_env;
pub mod mcp_approvals;
pub mod metrics_tracker;
pub mod provider_ops;
pub mod subagent_coordinator;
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
pub mod prompt_queue;
#[doc(hidden)]
pub mod stdio_transport;
#[doc(hidden)]
pub mod view_publisher;

pub(crate) mod background_task_output;
pub(crate) mod diff_builder;
pub(crate) mod time;
pub(crate) mod transcript_reducer;
