#[cfg(any(test, feature = "test-support"))]
pub use client::{AcpClient, AcpLaunchConfig};
#[cfg(any(test, feature = "test-support"))]
pub use dialect::AcpDialect;

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use client::AcpClient;
pub(crate) use harness::AcpHarness;

#[doc(hidden)]
pub mod normalize;

pub(crate) mod client;
pub(crate) mod config;
pub(crate) mod descriptor;
pub(crate) mod dialect;
pub(crate) mod harness;
pub(crate) mod preset;
pub(crate) mod presets;
pub(crate) mod probe;
pub(crate) mod subagent_dialects;
pub(crate) mod workspace;
