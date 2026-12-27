//! Concrete agent harness backends and built-in [`nmd_agent_core::harness::HarnessRegistry`] assembly.

pub use registry::builtin_registry;
#[cfg(any(test, feature = "test-support"))]
pub use registry::{HarnessTestOverrides, builtin_registry_with_overrides};

pub mod acp;
pub mod claude;
pub mod codex;
pub mod dsh;
pub mod session_logs;

pub(crate) mod antigravity;
pub(crate) mod registry;
pub(crate) mod shared;
