//! Concrete agent harness backends and built-in [`nmd_agent_core::harness::HarnessRegistry`] assembly.

pub use registry::builtin_registry;
#[cfg(any(test, feature = "test-support"))]
pub use registry::{HarnessTestOverrides, builtin_registry_with_overrides};

#[cfg(any(test, feature = "test-support"))]
pub mod acp;
#[cfg(any(test, feature = "test-support"))]
pub mod claude;
#[cfg(any(test, feature = "test-support"))]
pub mod codex;
#[cfg(any(test, feature = "test-support"))]
pub mod dsh;

#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod acp;
pub(crate) mod antigravity;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod claude;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod codex;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod dsh;
pub(crate) mod registry;
pub(crate) mod session_logs;
pub(crate) mod shared;
