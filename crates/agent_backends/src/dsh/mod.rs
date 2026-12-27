#[cfg(any(test, feature = "test-support"))]
pub use client::DshClient;
#[cfg(any(test, feature = "test-support"))]
pub use pool::{
    DEFAULT_DSH_IDLE_SHUTDOWN, DEFAULT_DSH_STARTUP_TIMEOUT, DshBackendHandle, DshCatalog,
    DshPoolKey, DshProcessPool, DshServerConfig, DshServerConnector, DshServerMessage,
    DshSharedServer, ProcessDshConnector,
};
#[cfg(any(test, feature = "test-support"))]
pub use transport::{
    DEFAULT_DSH_HTTP_TIMEOUT, DSH_REMOTE_STREAM_MUX_PATH, DshRpcClient, DshRpcError,
    DshSessionAuth, DshStreamEvent, DshStreamHandle, MAX_DSH_FRAME_BYTES, ParsedHttpUrl,
    exchange_dsh_launch_token, parse_http_url,
};

pub(crate) use harness::DshHarness;

#[doc(hidden)]
pub mod normalize;

pub(crate) mod client;
pub(crate) mod config;
pub(crate) mod descriptor;
pub(crate) mod harness;
pub(crate) mod pool;
pub(crate) mod probe;
pub(crate) mod transport;
