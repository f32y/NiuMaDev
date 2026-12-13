pub use client::{ClaudeClient, ClaudeLaunchConfig};
#[cfg(any(test, feature = "test-support"))]
pub use client::{ClaudeStreamConnector, ConnectedClaudeStreams};

pub(crate) mod client;
pub(crate) mod normalize;
pub(crate) mod subagent_tracker;
