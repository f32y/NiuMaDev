pub use active_turn::{ActiveTurn, ActiveTurnSlot, ActiveTurnWaiter};
pub use agent_client::ClientIdentity;
pub use auth_errors::is_common_auth_error;
pub use background_task_output::{
    background_task_output_preview_snapshot, load_background_task_output_blocking,
    load_background_task_output_with_registry,
};
pub use diff_builder::ensure_items_diffs_precomputed;
pub use error::ChatError;
pub use title_coordinator::{TitleGenerationCoordinator, TitleGenerationTicket};
pub use view_publisher::DEFAULT_COALESCE_MS;

pub mod active_turn;
pub mod agent_client;
pub mod auth_errors;
pub mod backend_pool;
pub mod background_task_output;
pub mod client_lifecycle;
pub mod diff_builder;
pub mod error;
pub mod harness;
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
pub mod title_coordinator;
pub mod transcript_reducer;
pub mod utils;
pub mod view_publisher;

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
