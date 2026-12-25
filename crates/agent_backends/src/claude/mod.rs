pub use client::{ClaudeClient, ClaudeLaunchConfig};
#[cfg(any(test, feature = "test-support"))]
pub use client::{ClaudeStreamConnector, ConnectedClaudeStreams};

#[doc(hidden)]
pub mod normalize;

pub(crate) mod client;
pub(crate) mod subagent_tracker;
