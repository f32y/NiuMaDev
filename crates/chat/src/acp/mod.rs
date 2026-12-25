pub use client::{AcpClient, AcpLaunchConfig};
pub use dialect::AcpDialect;

pub(crate) mod background_tasks;
pub(crate) mod client;
pub(crate) mod dialect;
pub(crate) mod normalize;
pub(crate) mod subagent_dialects;
pub(crate) mod subagent_loader;
