//! Windows-specific OS integrations (process jobs, DPAPI, locale, memory, IPC, Toast, Explorer, thread pool, async pipes).

pub mod async_pipe;
pub mod ntapi;

pub(crate) mod env;
pub(crate) mod fonts;
pub(crate) mod ipc;
pub(crate) mod locale;
pub(crate) mod memory;
pub(crate) mod notifications;
pub(crate) mod process;
pub(crate) mod secret_protect;
pub(crate) mod shell_integration;
pub(crate) mod thread_pool;
