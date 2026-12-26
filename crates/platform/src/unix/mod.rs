//! Shared Unix, Linux, and iOS OS integrations.

#[cfg(target_os = "linux")]
pub(crate) mod memory;
pub(crate) mod process;
#[cfg(any(target_os = "linux", target_os = "ios"))]
pub(crate) mod secret_protect;
