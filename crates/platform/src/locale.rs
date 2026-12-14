//! Host operating system UI locale detection.

use std::env;

#[cfg(target_os = "macos")]
use crate::macos::locale as macos_locale;
#[cfg(windows)]
use crate::windows::locale as windows_locale;

/// Queries the host OS for the user's preferred locale tag (BCP-47 or POSIX), falling back to
/// `LC_ALL` / `LC_MESSAGES` / `LANG` environment variables.
pub fn detect_os_locale_tag() -> Option<String> {
    detect_platform_locale_tag().or_else(detect_env_locale_tag)
}

/// Queries platform-native locale APIs (`GetUserDefaultLocaleName` on Windows,
/// `CFLocaleCopyPreferredLanguages` on macOS).
pub fn detect_platform_locale_tag() -> Option<String> {
    #[cfg(windows)]
    {
        windows_locale::detect_platform_locale_tag()
    }

    #[cfg(target_os = "macos")]
    {
        macos_locale::detect_platform_locale_tag()
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// Inspects standard POSIX locale environment variables (`LC_ALL`, `LC_MESSAGES`, `LANG`).
pub fn detect_env_locale_tag() -> Option<String> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = env::var(key) {
            let trimmed = value.trim();

            if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("c") && trimmed != "POSIX" {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}
