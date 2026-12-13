//! macOS-specific OS integrations (CoreFoundation locale, mach2 memory, Keychain).

pub(crate) mod locale;
pub(crate) mod memory;
pub(crate) mod secret_protect;
