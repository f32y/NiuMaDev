//! Shared Unix, Linux, and iOS OS integrations.

#[cfg(target_os = "linux")]
pub(crate) mod memory;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub(crate) mod notifications;
pub(crate) mod process;
#[cfg(any(target_os = "linux", target_os = "ios"))]
pub(crate) mod secret_protect;
