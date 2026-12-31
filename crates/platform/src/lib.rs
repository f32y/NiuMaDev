//! Cross-platform OS primitives and desktop integrations shared across workspace crates.

#[cfg(windows)]
pub use self::process::{KillOnCloseJob, ProcessTree};
pub use self::process::{ProcessTracker, configure_no_window};
#[cfg(windows)]
pub use self::windows::async_pipe;
#[cfg(windows)]
pub use self::windows::ntapi;

pub mod capabilities;
pub mod dirs;
pub mod fonts;
pub mod fs;
pub mod ipc;
pub mod locale;
pub mod login_env;
pub mod memory;
pub mod net;
pub mod notifications;
pub mod path;
pub mod process;
pub mod process_stdio;
pub mod secret_protect;
pub mod shell_integration;
pub mod signal;
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub mod thread_pool;
pub mod timezone;
pub mod worker;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
