//! Platform user-data directory resolution and host OS identification.

use std::env;
use std::path::PathBuf;

/// Returns the canonical lowercase platform identifier for the current compilation target.
pub const fn current_os_tag() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macos"
    }

    #[cfg(target_os = "windows")]
    {
        "windows"
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "linux"
    }
}

/// Resolves the platform user-data directory for `app_name`, respecting `env_override` when set.
pub fn resolve_data_dir(env_override: &str, app_name: &str) -> PathBuf {
    if !env_override.is_empty()
        && let Some(override_dir) = env::var_os(env_override)
        && !override_dir.is_empty()
    {
        return PathBuf::from(override_dir);
    }

    #[cfg(target_os = "macos")]
    if let Some(home) = env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join(app_name);
    }

    #[cfg(target_os = "windows")]
    if let Some(local_app_data) = env::var_os("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return PathBuf::from(local_app_data).join(app_name);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = env::var_os("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join(app_name);
        }

        if let Some(home) = env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join(app_name);
        }
    }

    env::temp_dir().join(app_name)
}
