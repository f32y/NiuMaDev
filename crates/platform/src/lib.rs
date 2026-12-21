//! Cross-platform OS primitives and desktop integrations shared across workspace crates.

#[cfg(windows)]
pub use self::process::{KillOnCloseJob, ProcessTree};
pub use self::process::{ProcessTracker, configure_no_window};

pub mod blocking;
pub mod dirs;
pub mod fonts;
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
pub mod timezone;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
