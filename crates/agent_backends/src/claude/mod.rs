pub use client::{ClaudeClient, ClaudeLaunchConfig, send_ephemeral_control_request};
#[cfg(any(test, feature = "test-support"))]
pub use client::{ClaudeStreamConnector, ConnectedClaudeStreams};

pub(crate) use harness::ClaudeHarness;

#[doc(hidden)]
pub mod normalize;

pub(crate) mod archive;
pub(crate) mod client;
pub(crate) mod config;
pub(crate) mod descriptor;
pub(crate) mod harness;
pub(crate) mod probe;
pub(crate) mod quota;
pub(crate) mod subagent_tracker;
pub(crate) mod workspace;
