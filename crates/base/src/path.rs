//! Pure OS-agnostic path string and `file://` URI normalization shared across workspace crates.

use std::path::Path;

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

/// Normalizes a path string into a canonical comparison key with explicit case-folding control.
///
/// Strips whitespace, Windows verbatim prefixes (`\\?\`, `\\?\UNC\`, `//?/`, `//?/UNC/`), and
/// leading slashes before Windows drive letters (`/C:/...`), converts backslashes to `/`, trims
/// redundant trailing slashes while preserving `/` and `C:/` drive roots, and optionally folds
/// case when `case_insensitive` is `true`.
pub fn normalize_path_for_compare_with(raw: &str, case_insensitive: bool) -> String {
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

    if case_insensitive {
        canonical.to_lowercase()
    } else {
        canonical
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

/// Returns true when `raw` targets a UNC/network share, NT device namespace, NUL-containing path,
/// or reserved Windows DOS device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0-9`, `LPT0-9`, `CONIN$`,
/// `CONOUT$`).
pub fn is_network_or_device_path(raw: &str) -> bool {
    if raw.contains('\0') {
        return true;
    }

    let trimmed = raw.trim();

    if trimmed.starts_with("\\\\")
        || trimmed.starts_with("//")
        || trimmed.starts_with(r"\?")
        || trimmed.starts_with(r"\.")
    {
        return true;
    }

    let normalized = trimmed.replace('\\', "/");

    let base = normalized
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim_end_matches([' ', '.']);
    let stem = base.split('.').next().unwrap_or("");
    is_windows_device_stem(stem)
}

fn is_windows_device_stem(stem: &str) -> bool {
    if stem.eq_ignore_ascii_case("con")
        || stem.eq_ignore_ascii_case("prn")
        || stem.eq_ignore_ascii_case("aux")
        || stem.eq_ignore_ascii_case("nul")
        || stem.eq_ignore_ascii_case("conin$")
        || stem.eq_ignore_ascii_case("conout$")
    {
        return true;
    }

    let rest = if let Some(tail) = strip_ascii_prefix(stem, "com") {
        tail
    } else if let Some(tail) = strip_ascii_prefix(stem, "lpt") {
        tail
    } else {
        return false;
    };

    let mut chars = rest.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('0'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}'), None)
    )
}

/// Strips an ASCII case-insensitive prefix from `input`, returning the remaining slice.
pub fn strip_ascii_prefix<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if starts_with_ignore_ascii_case(input, prefix) {
        Some(&input[prefix.len()..])
    } else {
        None
    }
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

/// Converts a local path into an RFC 8089 `file://` URI using forward slashes.
pub fn local_path_to_file_uri(path: &str) -> String {
    let normalized = normalize_local_path(path).replace('\\', "/");

    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}

/// Returns true when `raw_path` ends with a locally previewable image extension, ignoring any
/// trailing `?query` or `#fragment`.
pub fn is_previewable_image_path(raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    let without_suffix = &trimmed[..trimmed.find(['?', '#']).unwrap_or(trimmed.len())];

    !without_suffix.is_empty()
        && Path::new(without_suffix)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png"
                        | "jpg"
                        | "jpeg"
                        | "webp"
                        | "gif"
                        | "bmp"
                        | "ico"
                        | "tif"
                        | "tiff"
                        | "svg"
                )
            })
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

/// Lexically joins a relative path onto `base` without touching the filesystem.
///
/// Normalizes `file://` URIs and `/C:/...` prefixes on `base`, strips repeated leading `./` or
/// `.\` segments from `relative`, preserves bare POSIX (`/`) and Windows drive (`C:/`, `C:\`)
/// roots, and harmonizes path separators with `base`.
pub fn join_lexical_path(base: &str, relative: &str) -> String {
    let norm_base = normalize_local_path(base);
    let use_backslash = (is_windows_drive_path(&norm_base) && norm_base.contains('\\'))
        || (norm_base.contains('\\') && !norm_base.contains('/'));
    let sep = if use_backslash { '\\' } else { '/' };

    let mut rel = relative;

    while let Some(stripped) = rel.strip_prefix("./").or_else(|| rel.strip_prefix(".\\")) {
        rel = stripped;
    }

    let normalized_rel = if use_backslash {
        rel.replace('/', "\\")
    } else {
        rel.replace('\\', "/")
    };

    let base_is_bare_root = norm_base == "/"
        || (norm_base.len() == 3
            && norm_base.as_bytes()[0].is_ascii_alphabetic()
            && norm_base.as_bytes()[1] == b':'
            && matches!(norm_base.as_bytes()[2], b'/' | b'\\'));

    let trimmed_base = if base_is_bare_root {
        norm_base.as_str()
    } else {
        norm_base.trim_end_matches(['/', '\\'])
    };

    if trimmed_base.is_empty() {
        if norm_base.starts_with(['/', '\\']) {
            return format!("{sep}{normalized_rel}");
        }
        return normalized_rel;
    }

    if normalized_rel.is_empty() {
        trimmed_base.to_string()
    } else if trimmed_base.ends_with(['/', '\\']) {
        format!("{trimmed_base}{normalized_rel}")
    } else {
        format!("{trimmed_base}{sep}{normalized_rel}")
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
        assert_eq!(normalize_path_for_compare_with("", false), "");
        assert_eq!(normalize_path_for_compare_with("   ", false), "");
        assert_eq!(normalize_path_for_compare_with("/", false), "/");
        assert_eq!(normalize_path_for_compare_with("///", false), "/");

        assert_eq!(
            normalize_path_for_compare_with(r"\\?\C:\Projects\Demo\", true),
            normalize_path_for_compare_with("/c:/projects/demo", true)
        );
        assert_eq!(
            normalize_path_for_compare_with(r"\\?\unc\fileserver\share\repo\", false),
            normalize_path_for_compare_with("//fileserver/share/repo", false)
        );
        assert_eq!(
            normalize_path_for_compare_with(r"C:\", false),
            normalize_path_for_compare_with("C:", false)
        );
        assert!(normalize_path_for_compare_with(r"C:\", false).ends_with(":/"));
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

    #[test]
    fn rejects_network_and_windows_device_paths() {
        assert!(is_network_or_device_path(r"\\server\share\file.html"));
        assert!(is_network_or_device_path("//server/share/file.html"));
        assert!(is_network_or_device_path(r"\?\C:\Projects\Demo\file.html"));
        assert!(is_network_or_device_path(r"\.\PhysicalDrive0"));
        assert!(is_network_or_device_path("/tmp/bad\0.html"));
        assert!(is_network_or_device_path(r"C:\Projects\Demo\NUL.html"));
        assert!(is_network_or_device_path(r"C:\Projects\Demo\con"));
        assert!(is_network_or_device_path("/tmp/COM1.png"));
        assert!(is_network_or_device_path("/tmp/lpt\u{00B2}.html"));
        assert!(is_network_or_device_path(r"C:\Projects\Demo\CONIN$.txt"));

        assert!(!is_network_or_device_path("/tmp/report.html"));
        assert!(!is_network_or_device_path(r"C:\Projects\Demo\console.html"));
        assert!(!is_network_or_device_path(
            r"C:\Projects\Demo\null_check.png"
        ));
    }

    #[test]
    fn split_display_file_path_strips_workspace_root_and_separates_dir() {
        let (base, dir) = split_display_file_path("crates/chat_ui/src/diff_summary.rs", None);
        assert_eq!(base, "diff_summary.rs");
        assert_eq!(dir.as_deref(), Some("crates/chat_ui/src"));
        let (root_base, root_dir) = split_display_file_path("Cargo.toml", None);
        assert_eq!(root_base, "Cargo.toml");
        assert_eq!(root_dir, None);

        let (win_base, win_dir) = split_display_file_path(
            "C:\\Projects\\Demo\\crates\\app\\src\\main.rs",
            Some("c:\\projects\\demo\\"),
        );
        assert_eq!(win_base, "main.rs");
        assert_eq!(win_dir.as_deref(), Some("crates/app/src"));
        let (dot_base, dot_dir) = split_display_file_path("./docs/readme.md", None);
        assert_eq!(dot_base, "readme.md");
        assert_eq!(dot_dir.as_deref(), Some("docs"));
    }

    #[test]
    fn joins_lexical_paths_across_posix_windows_and_file_uris() {
        assert_eq!(
            join_lexical_path("/Users/dev/repo", "./src/main.rs"),
            "/Users/dev/repo/src/main.rs"
        );
        assert_eq!(
            join_lexical_path("/Users/dev/repo/", "././docs\\plan.md"),
            "/Users/dev/repo/docs/plan.md"
        );
        assert_eq!(join_lexical_path("/", "etc/hosts"), "/etc/hosts");
        assert_eq!(
            join_lexical_path(r"C:\Projects\Demo", "./src/lib.rs"),
            r"C:\Projects\Demo\src\lib.rs"
        );
        assert_eq!(
            join_lexical_path(r"C:\", "Projects/arch.png"),
            r"C:\Projects\arch.png"
        );
        assert_eq!(
            join_lexical_path("file:///Users/dev/repo", "docs/pic.png"),
            "/Users/dev/repo/docs/pic.png"
        );
    }
}
