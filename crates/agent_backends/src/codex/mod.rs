#[cfg(any(test, feature = "test-support"))]
pub use client::CodexClient;
#[cfg(any(test, feature = "test-support"))]
pub use pool::{
    CodexCatalog, CodexPoolKey, CodexProcessPool, CodexServerConfig, CodexServerConnector,
    CodexServerMessage, CodexSharedServer, ConnectedCodexServer, DEFAULT_CODEX_IDLE_SHUTDOWN,
    ProcessCodexConnector,
};

pub(crate) use harness::CodexHarness;

#[doc(hidden)]
pub mod normalize;

pub(crate) mod archive;
pub(crate) mod client;
pub(crate) mod config;
pub(crate) mod descriptor;
pub(crate) mod harness;
pub(crate) mod pool;
pub(crate) mod probe;
pub(crate) mod quota;
pub(crate) mod session_log;
pub(crate) mod title;
pub(crate) mod workspace;
