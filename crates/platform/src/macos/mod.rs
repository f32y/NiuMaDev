//! macOS-specific OS integrations (CoreFoundation locale, mach2 memory, Keychain, GCD).

pub(crate) mod fonts;
pub(crate) mod locale;
pub(crate) mod memory;
pub(crate) mod secret_protect;
pub(crate) mod thread_pool;
