//! Host-OS path normalization, home-directory discovery, and native path conversion.

pub use nmd_base::path::strip_windows_verbatim_prefix;

use std::env;
use std::path::PathBuf;

use nmd_base::path::normalize_path_for_compare_with;

/// Returns `true` on platforms whose default filesystems compare paths case-insensitively
/// (Windows and macOS).
pub const fn host_path_case_insensitive() -> bool {
    cfg!(any(windows, target_os = "macos"))
}

/// Normalizes a filesystem path into a canonical host-OS comparison key.
///
/// Strips whitespace, Windows verbatim prefixes, and leading slashes before Windows drive letters
/// (`/C:/...`), converts backslashes to `/`, trims redundant trailing slashes while preserving `/`
/// and `C:/` drive roots, and folds case on case-insensitive host platforms (Windows and macOS).
pub fn normalize_path_for_compare(raw: &str) -> String {
    let canonical = normalize_path_for_compare_with(raw, false);

    #[cfg(windows)]
    {
        canonical.to_ascii_lowercase()
    }

    #[cfg(target_os = "macos")]
    {
        canonical.to_lowercase()
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        canonical
    }
}

/// Resolves the current user's home directory from process environment variables.
///
/// On Windows, checks `USERPROFILE`, then `HOMEDRIVE` + `HOMEPATH`, and falls back to `HOME`.
/// On Unix, checks `HOME` first and falls back to `USERPROFILE`.
pub fn resolve_home_dir() -> Option<PathBuf> {
    resolve_home_dir_from_lookup(|key| env::var(key).ok())
}

/// Resolves a home directory using a custom environment variable lookup closure with host-OS
/// precedence rules.
pub fn resolve_home_dir_from_lookup<F>(lookup: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let non_empty = |key: &str| -> Option<String> {
        lookup(key)
            .map(|val| val.trim().to_string())
            .filter(|val| !val.is_empty())
    };

    if cfg!(windows) {
        if let Some(profile) = non_empty("USERPROFILE") {
            return Some(PathBuf::from(profile));
        }

        if let (Some(drive), Some(path)) = (non_empty("HOMEDRIVE"), non_empty("HOMEPATH")) {
            return Some(PathBuf::from(format!("{drive}{path}")));
        }

        non_empty("HOME").map(PathBuf::from)
    } else {
        non_empty("HOME")
            .or_else(|| non_empty("USERPROFILE"))
            .map(PathBuf::from)
    }
}

/// Converts a normalized local path string to a `PathBuf` with host-native path separators
/// (`\` on Windows) so OS launchers (`ShellExecuteW`, Explorer `/select,`) and `Path::is_absolute`
/// handle it cleanly.
pub fn to_native_path_buf(normalized_local_path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(normalized_local_path.replace('/', "\\"))
    } else {
        PathBuf::from(normalized_local_path)
    }
}

/// Expands a leading `~/` or `~\` against [`resolve_home_dir`] if present, returning a host-native
/// `PathBuf`.
pub fn expand_leading_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
        && let Some(home) = resolve_home_dir()
    {
        return home.join(to_native_path_buf(rest));
    }

    to_native_path_buf(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths_for_comparison_consistently() {
        assert_eq!(normalize_path_for_compare(""), "");
        assert_eq!(normalize_path_for_compare("   "), "");
        assert_eq!(normalize_path_for_compare("/"), "/");
        assert_eq!(normalize_path_for_compare("///"), "/");

        assert_eq!(
            normalize_path_for_compare(r"\\?\C:\Projects\Demo\"),
            normalize_path_for_compare("/C:/Projects/Demo")
        );
        assert_eq!(
            normalize_path_for_compare(r"\\?\unc\fileserver\share\repo\"),
            normalize_path_for_compare("//fileserver/share/repo")
        );
        assert_eq!(
            normalize_path_for_compare(r"C:\"),
            normalize_path_for_compare("C:")
        );
        assert!(normalize_path_for_compare(r"C:\").ends_with(":/"));
    }

    #[test]
    fn resolves_home_dir_with_platform_priority() {
        let resolved = resolve_home_dir_from_lookup(|key| match key {
            "USERPROFILE" => Some(r"C:\Users\alice".to_string()),
            "HOME" => Some("/c/Users/alice".to_string()),
            _ => None,
        });

        if cfg!(windows) {
            assert_eq!(resolved, Some(PathBuf::from(r"C:\Users\alice")));
        } else {
            assert_eq!(resolved, Some(PathBuf::from("/c/Users/alice")));
        }

        let drive_fallback = resolve_home_dir_from_lookup(|key| match key {
            "HOMEDRIVE" => Some("C:".to_string()),
            "HOMEPATH" => Some(r"\Users\bob".to_string()),
            _ => None,
        });

        if cfg!(windows) {
            assert_eq!(drive_fallback, Some(PathBuf::from(r"C:\Users\bob")));
        } else {
            assert_eq!(drive_fallback, None);
        }
    }
}
