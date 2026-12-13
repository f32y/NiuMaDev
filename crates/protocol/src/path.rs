//! Cross-platform local path and `file://` URI normalization shared across workspace crates.

use std::env;
use std::path::{Path, PathBuf};

/// Removes Windows extended-length verbatim prefixes (`\\?\`, `\\?\UNC\`, `//?/`, `//?/UNC/`)
/// emitted by `fs::canonicalize` so paths match regular user-facing paths.
pub fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if rest.len() >= 4
            && rest.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
            && rest.as_bytes()[3] == b'\\'
        {
            return format!(r"\\{}", &rest[4..]);
        }

        return rest.to_string();
    }

    if let Some(rest) = raw.strip_prefix("//?/") {
        if rest.len() >= 4
            && rest.as_bytes()[..3].eq_ignore_ascii_case(b"UNC")
            && rest.as_bytes()[3] == b'/'
        {
            return format!("//{}", &rest[4..]);
        }

        return rest.to_string();
    }

    raw.to_string()
}

/// Normalizes a filesystem path into a canonical comparison key across workspace crates.
///
/// Strips whitespace, Windows verbatim prefixes (`\\?\`, `\\?\UNC\`, `//?/`, `//?/UNC/`), and
/// leading slashes before Windows drive letters (`/C:/...`), converts backslashes to `/`, trims
/// redundant trailing slashes while preserving `/` and `C:/` drive roots, and folds case on
/// case-insensitive platforms (Windows and macOS).
pub fn normalize_path_for_compare(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return String::new();
    }

    let stripped = strip_windows_verbatim_prefix(trimmed);
    let slashed = strip_windows_drive_leading_slash(&stripped).replace('\\', "/");

    let without_trailing = slashed.trim_end_matches('/');

    let canonical = if without_trailing.is_empty() {
        "/".to_string()
    } else if without_trailing.len() == 2
        && without_trailing.as_bytes()[0].is_ascii_alphabetic()
        && without_trailing.as_bytes()[1] == b':'
    {
        format!("{without_trailing}/")
    } else {
        without_trailing.to_string()
    };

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
/// On Windows, checks `USERPROFILE`, then `HOMEDRIVE` + `HOMEPATH`, and falls back to `HOME`
/// (which Git Bash or MSYS2 may set to a POSIX-style path). On Unix, checks `HOME` first and
/// falls back to `USERPROFILE`.
pub fn resolve_home_dir() -> Option<PathBuf> {
    resolve_home_dir_from_lookup(|key| env::var(key).ok())
}

/// Resolves a home directory using a custom environment variable lookup closure.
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

/// Strips a leading `/` or `\` before a Windows drive letter (such as `/C:/tmp/foo` -> `C:/tmp/foo`)
/// while leaving POSIX paths (`/tmp/foo`) and UNC paths (`//server/share`) untouched.
pub fn strip_windows_drive_leading_slash(path: &str) -> &str {
    let bytes = path.as_bytes();

    if bytes.len() >= 3
        && matches!(bytes[0], b'/' | b'\\')
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && bytes.get(3).is_none_or(|&b| matches!(b, b'/' | b'\\'))
    {
        &path[1..]
    } else {
        path
    }
}

/// Returns true when `path` starts with a Windows drive prefix (`C:`, `C:/...`, or `C:\...`).
pub fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();

    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2).is_none_or(|&b| matches!(b, b'/' | b'\\'))
}

/// Returns true when `path` is an absolute local path on Unix or Windows, including malformed
/// `/C:/...` drive paths and `~/...` home-relative paths.
pub fn is_local_absolute_path(path: &str) -> bool {
    let clean = strip_windows_drive_leading_slash(path.trim());

    clean.starts_with('/')
        || clean.starts_with("\\\\")
        || clean.starts_with("~/")
        || clean.starts_with("~\\")
        || is_windows_drive_path(clean)
}

/// Decodes a local `file://` URI (`file:///...`, `file://localhost/...`, or `file://C:/...`)
/// into a filesystem path, percent-decoding UTF-8 sequences (including `%20` and `%3A`) and
/// stripping any leading slash before a Windows drive letter.
///
/// Rejects remote authorities such as `file://remote.example/share/foo`.
pub fn parse_file_uri_to_local_path(raw: &str) -> Option<String> {
    parse_file_uri_internal(raw, false)
}

/// Decodes an OSC 7 `file://<host>/path` URI or plain working directory into a normalized path,
/// accepting local machine hostnames emitted by shell integration hooks.
pub fn normalize_osc7_cwd(raw: &str) -> String {
    let trimmed = raw.trim();

    if let Some(decoded) = parse_file_uri_internal(trimmed, true) {
        return decoded;
    }

    strip_windows_drive_leading_slash(trimmed).to_string()
}

/// Normalizes a local path or `file://` URI into a clean local path string:
/// - decodes local `file://` URIs including percent-encoded UTF-8 bytes
/// - strips Windows leading-slash drive prefixes (`/C:/...` -> `C:/...`)
/// - preserves relative paths and POSIX absolute paths unchanged
pub fn normalize_local_path(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return String::new();
    }

    if let Some(decoded) = parse_file_uri_to_local_path(trimmed) {
        return decoded;
    }

    strip_windows_drive_leading_slash(trimmed).to_string()
}

/// Normalizes `raw` and converts path separators to the host OS convention (`\` on Windows)
/// so OS launchers (`ShellExecuteW`, Explorer `/select,`) and `Path::is_absolute` handle it cleanly.
pub fn local_path_to_native_path_buf(raw: &str) -> PathBuf {
    let normalized = normalize_local_path(raw);

    if cfg!(windows) {
        PathBuf::from(normalized.replace('/', "\\"))
    } else {
        PathBuf::from(normalized)
    }
}

/// Converts a local path into an RFC 8089 `file://` URI using forward slashes.
pub fn local_path_to_file_uri(path: &str) -> String {
    let normalized = normalize_local_path(path).replace('\\', "/");

    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}

/// Returns the workspace-relative forward-slash path when `path` resides inside `workspace_root`,
/// normalizing `file://` URIs, Windows verbatim and `/C:/...` prefixes, separators, and drive case.
pub fn relative_path_within_root(path: &str, workspace_root: &str) -> Option<String> {
    let norm_root =
        strip_windows_verbatim_prefix(&normalize_local_path(workspace_root)).replace('\\', "/");

    if norm_root.is_empty() {
        return None;
    }

    let norm_path = strip_windows_verbatim_prefix(&normalize_local_path(path)).replace('\\', "/");

    let trimmed_root = norm_root.trim_end_matches('/');

    if trimmed_root.is_empty() {
        return norm_path
            .strip_prefix('/')
            .filter(|rest| !rest.is_empty())
            .map(str::to_string);
    }

    if norm_path.len() <= trimmed_root.len() {
        return None;
    }

    let prefix_matches = if is_windows_drive_path(trimmed_root) {
        norm_path
            .get(..trimmed_root.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(trimmed_root))
    } else {
        norm_path.starts_with(trimmed_root)
    };

    if prefix_matches
        && let Some(rest) = norm_path.get(trimmed_root.len()..)
        && let Some(stripped) = rest.strip_prefix('/')
        && !stripped.is_empty()
    {
        return Some(stripped.to_string());
    }

    None
}

/// Returns true when `input` starts with ASCII `prefix` (case-insensitive) without slicing on
/// potentially non-UTF-8 byte boundaries.
pub fn starts_with_ignore_ascii_case(input: &str, prefix: &str) -> bool {
    input
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn parse_file_uri_internal(raw: &str, allow_any_host: bool) -> Option<String> {
    let trimmed = raw.trim();

    if !starts_with_ignore_ascii_case(trimmed, "file://") {
        return None;
    }

    let rest = &trimmed[7..];

    if rest.is_empty() {
        return None;
    }

    let path_part = if rest.starts_with('/') {
        rest
    } else if starts_with_ignore_ascii_case(rest, "localhost")
        && rest.as_bytes().get(9).is_none_or(|&b| b == b'/')
    {
        let tail = &rest[9..];

        if tail.is_empty() {
            return None;
        }

        tail
    } else if starts_with_windows_drive_or_encoded(rest) {
        rest
    } else if allow_any_host {
        let slash = rest.find('/')?;

        &rest[slash..]
    } else {
        return None;
    };

    let decoded = String::from_utf8(percent_decode_bytes(path_part)).ok()?;
    let cleaned = strip_windows_drive_leading_slash(&decoded);

    if cleaned.is_empty() {
        return None;
    }

    Some(cleaned.to_string())
}

fn starts_with_windows_drive_or_encoded(input: &str) -> bool {
    if is_windows_drive_path(input) {
        return true;
    }

    let bytes = input.as_bytes();

    bytes.len() >= 4
        && bytes[0].is_ascii_alphabetic()
        && bytes
            .get(1..4)
            .is_some_and(|slice| slice.eq_ignore_ascii_case(b"%3a"))
        && bytes.get(4).is_none_or(|&b| matches!(b, b'/' | b'\\'))
}

/// Decodes percent-encoded `%XX` byte sequences in `input`, leaving invalid sequences intact.
pub fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let raw = input.as_bytes();

    let mut out = Vec::with_capacity(raw.len());
    let mut idx = 0;

    while idx < raw.len() {
        if raw[idx] == b'%'
            && idx + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[idx + 1]), hex_nibble(raw[idx + 2]))
        {
            out.push((hi << 4) | lo);

            idx += 3;

            continue;
        }

        out.push(raw[idx]);

        idx += 1;
    }

    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Returns a short display label (`parent/file` or `file`) for a raw local path.
pub fn short_display_path(raw: &str) -> String {
    let normalized = normalize_local_path(raw).replace('\\', "/");

    if normalized.is_empty() {
        return "file".to_string();
    }

    let path = Path::new(&normalized);

    if let Some(file_name) = path.file_name().and_then(|value| value.to_str()) {
        if let Some(parent) = path
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|value| value.to_str())
            && !parent.is_empty()
            && parent != "."
            && parent != "/"
        {
            return format!("{parent}/{file_name}");
        }

        return file_name.to_string();
    }

    normalized
}

/// Splits a file path into `(basename, optional_dir)`, stripping `workspace_root` when present
/// and normalizing separators to forward slashes.
pub fn split_display_file_path(
    raw: &str,
    workspace_root: Option<&str>,
) -> (String, Option<String>) {
    let normalized = normalize_local_path(raw).replace('\\', "/");

    if normalized.is_empty() {
        return ("file".to_string(), None);
    }

    let relative = workspace_root
        .and_then(|root| relative_path_within_root(&normalized, root))
        .unwrap_or(normalized);

    let cleaned = relative.strip_prefix("./").unwrap_or(&relative);

    match cleaned.rsplit_once('/') {
        Some((dir, base)) if !base.is_empty() => {
            let dir_opt = (!dir.is_empty() && dir != ".").then(|| dir.to_string());

            (base.to_string(), dir_opt)
        }
        _ => (cleaned.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_windows_leading_slash_and_file_uris() {
        assert_eq!(
            normalize_local_path("/C:/Projects/Demo/src/lib.rs"),
            "C:/Projects/Demo/src/lib.rs"
        );
        assert_eq!(
            normalize_local_path("/c:\\Projects\\foo.rs"),
            "c:\\Projects\\foo.rs"
        );
        assert_eq!(
            normalize_local_path("file:///C:/Projects/Demo/src/lib.rs"),
            "C:/Projects/Demo/src/lib.rs"
        );
        assert_eq!(
            normalize_local_path("FILE://localhost/c%3A/Projects/My%20Repo/a.rs"),
            "c:/Projects/My Repo/a.rs"
        );
        assert_eq!(
            normalize_local_path("file://C:/Projects/foo.rs"),
            "C:/Projects/foo.rs"
        );
        assert_eq!(
            normalize_local_path("file://C%3A/Projects/foo.rs"),
            "C:/Projects/foo.rs"
        );
        assert_eq!(
            normalize_local_path("file:///tmp/my%20file.rs"),
            "/tmp/my file.rs"
        );
        assert_eq!(
            normalize_local_path("/Users/dev/project/src/lib.rs"),
            "/Users/dev/project/src/lib.rs"
        );
        assert_eq!(
            normalize_local_path("crates/chat_ui/src/diff_card.rs"),
            "crates/chat_ui/src/diff_card.rs"
        );
        assert_eq!(
            normalize_local_path("//server/share/file.rs"),
            "//server/share/file.rs"
        );
        assert_eq!(normalize_local_path("/a:b"), "/a:b");
    }

    #[test]
    fn rejects_remote_file_uri_authority_except_osc7() {
        assert_eq!(
            parse_file_uri_to_local_path("file://remote.example/share/pic.png"),
            None
        );
        assert_eq!(parse_file_uri_to_local_path("file://"), None);
        assert_eq!(parse_file_uri_to_local_path("file://localhost"), None);

        assert_eq!(
            normalize_osc7_cwd("file://MacBook.local/Users/dev/my%20repo"),
            "/Users/dev/my repo"
        );
        assert_eq!(
            normalize_osc7_cwd("file://MY-PC/C:/Users/dev/repo"),
            "C:/Users/dev/repo"
        );
    }

    #[test]
    fn strips_workspace_root_across_windows_slashes_and_uris() {
        assert_eq!(
            relative_path_within_root(
                "/C:/Projects/Demo/crates/chat_ui/src/diff_stats.rs",
                "C:\\Projects\\Demo"
            ),
            Some("crates/chat_ui/src/diff_stats.rs".to_string())
        );
        assert_eq!(
            relative_path_within_root(
                "file:///c%3A/Projects/Demo/crates/chat_ui/src/diff_stats.rs",
                "C:\\Projects\\Demo\\"
            ),
            Some("crates/chat_ui/src/diff_stats.rs".to_string())
        );
        assert_eq!(
            relative_path_within_root("/C:/Projects/Demo2/foo.rs", "C:\\Projects\\Demo"),
            None
        );
        assert_eq!(
            relative_path_within_root("/Users/dev/repo/src/main.rs", "/Users/dev/repo"),
            Some("src/main.rs".to_string())
        );
    }

    #[test]
    fn formats_rfc8089_file_uris() {
        assert_eq!(
            local_path_to_file_uri("C:\\Projects\\Demo\\src\\lib.rs"),
            "file:///C:/Projects/Demo/src/lib.rs"
        );
        assert_eq!(
            local_path_to_file_uri("/C:/Projects/Demo/src/lib.rs"),
            "file:///C:/Projects/Demo/src/lib.rs"
        );
        assert_eq!(
            local_path_to_file_uri("/Users/dev/repo/src/lib.rs"),
            "file:///Users/dev/repo/src/lib.rs"
        );
    }

    #[test]
    fn handles_multibyte_utf8_without_panicking_on_prefix_checks() {
        assert_eq!(parse_file_uri_to_local_path("横向滚动"), None);
        assert_eq!(parse_file_uri_to_local_path("file://横向滚动/文件"), None);
        assert_eq!(parse_file_uri_to_local_path("file://c滚/文件"), None);
        assert_eq!(normalize_local_path("横向滚动"), "横向滚动");
        assert_eq!(
            normalize_local_path("file:///C:/tmp/中文目录/测试.rs"),
            "C:/tmp/中文目录/测试.rs"
        );
    }

    #[test]
    fn strips_verbatim_and_unc_prefixes_case_insensitively() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Projects\Demo"),
            r"C:\Projects\Demo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("//?/C:/Projects/Demo"),
            "C:/Projects/Demo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\fileserver\share\repo"),
            r"\\fileserver\share\repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\unc\fileserver\share\repo"),
            r"\\fileserver\share\repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("//?/unc/fileserver/share/repo"),
            "//fileserver/share/repo"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("/Users/dev/repo"),
            "/Users/dev/repo"
        );
    }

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

    #[test]
    fn formats_short_display_path_and_root_relative_paths() {
        assert_eq!(
            short_display_path(r"C:\Projects\Demo\src\lib.rs"),
            "src/lib.rs"
        );
        assert_eq!(
            relative_path_within_root("/etc/hosts", "/"),
            Some("etc/hosts".to_string())
        );
        assert_eq!(relative_path_within_root("/", "/"), None);
        assert_eq!(
            relative_path_within_root(r"\\?\C:\Projects\Demo\src\lib.rs", r"C:\Projects\Demo"),
            Some("src/lib.rs".to_string())
        );
    }
}
