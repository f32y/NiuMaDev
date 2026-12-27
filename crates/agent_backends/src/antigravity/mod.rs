//! Antigravity harness implementation, ACP dialect hook, quota, archive, trust, and diagnostics.

pub(crate) use self::dialect::AntigravityDialectPlugin;
pub(crate) use self::harness::AntigravityHarness;

mod archive;
mod background_tasks;
mod config;
mod descriptor;
mod diagnostics;
mod dialect;
mod harness;
mod probe;
mod quota;
mod subagent_loader;
mod workspace;
