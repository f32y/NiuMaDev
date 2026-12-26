pub use client::{AcpClient, AcpLaunchConfig};
pub use dialect::AcpDialect;

#[doc(hidden)]
pub mod normalize;

pub(crate) mod client;
pub(crate) mod dialect;
pub(crate) mod subagent_dialects;
