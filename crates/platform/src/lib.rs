//! Cross-platform OS primitives and desktop integrations shared across workspace crates.

pub use self::process::configure_no_window;
#[cfg(windows)]
pub use self::process::{KillOnCloseJob, ProcessTree};

pub mod blocking;
pub mod dirs;
pub mod fs;
pub mod ipc;
pub mod locale;
pub mod login_env;
pub mod memory;
pub mod notifications;
pub mod path;
pub mod process;
pub mod secret_protect;
pub mod shell_integration;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
