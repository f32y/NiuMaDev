//! Antigravity harness implementation, ACP dialect hook, quota, archive, trust, and diagnostics.

#[cfg(any(test, feature = "test-support"))]
pub(crate) use self::dialect::AntigravityDialectPlugin;
pub(crate) use self::harness::AntigravityHarness;

mod archive;
mod background_tasks;
mod config;
mod descriptor;
mod diagnostics;
mod dialect;
mod harness;
mod paths;
mod probe;
mod quota;
mod session_log;
mod subagent_loader;
mod workspace;
