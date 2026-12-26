pub use agent_client::ClientIdentity;
pub use background_task_output::load_background_task_output_blocking;
pub use diff_builder::ensure_items_diffs_precomputed;
pub use error::ChatError;
pub use view_publisher::DEFAULT_COALESCE_MS;

pub mod agent_client;
pub mod antigravity_paths;
pub mod backend_pool;
pub mod background_task_output;
pub mod diff_builder;
pub mod drivers;
pub mod error;
pub mod host_events;
pub mod interaction_bridge;
pub mod json_rpc;
pub mod json_serde;
pub mod jsonl;
pub mod managed_process;
pub mod mcp_approvals;
pub mod normalize_common;
pub mod provider_env;
pub mod stdio_transport;
pub mod thought_level_memory;
pub mod time;
pub mod transcript_reducer;
pub mod utils;
pub mod view_publisher;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
