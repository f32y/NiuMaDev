//! Shared cross-crate utilities for serde, image/SVG sniffing, Markdown fencing,
//! and atomic file replacement.

#[cfg(not(target_arch = "wasm32"))]
use std::fs::{self, OpenOptions};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{self, Write};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::process;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Deserializer};

/// Serde helper that distinguishes an omitted field (`None`) from an explicit `null` (`Some(None)`).
pub(crate) fn deserialize_double_option<'de, T, D>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Serde `skip_serializing_if` predicate for default-false boolean fields.
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}

/// Returns whether `bytes` begins with an SVG document header (BOM-, whitespace-, and case-tolerant).
///
/// Uses lossy UTF-8 decoding on the 512-byte prefix so multi-byte characters split across the
/// sample boundary never cause a false negative.
pub fn looks_like_svg(bytes: &[u8]) -> bool {
    let sample_len = bytes.len().min(512);
    let prefix = String::from_utf8_lossy(&bytes[..sample_len]);
    let trimmed = prefix.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    let lower = trimmed.to_ascii_lowercase();

    lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg"))
}

/// Normalizes supported raster image MIME types (`image/jpg` -> `image/jpeg`, stripping MIME
/// parameters like `;charset=...`) and rejects unsupported types.
pub fn normalize_supported_image_media_type(raw: &str) -> Option<&'static str> {
    let base = raw.trim().to_ascii_lowercase();
    let media_type = base.split(';').next().unwrap_or("").trim();

    match media_type {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

/// Returns a backtick fence strictly longer than any contiguous backtick run inside `body`
/// (minimum 3 backticks).
pub fn safe_markdown_fence(body: &str) -> String {
    let mut max_run = 0usize;
    let mut current = 0usize;

    for ch in body.chars() {
        if ch == '`' {
            current += 1;
            max_run = max_run.max(current);
        } else {
            current = 0;
        }
    }

    "`".repeat(max_run.max(2) + 1)
}

/// Options controlling atomic temporary-file write-and-rename behavior.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtomicWriteOptions {
    /// Ensure parent directories exist before creating the temporary file.
    pub create_parents: bool,
    /// On Unix, open the temporary file with mode `0o600` at creation time (no umask TOCTOU window).
    pub mode_0600: bool,
    /// Call `File::sync_all()` before renaming the temporary file into place.
    pub sync_all: bool,
    /// If `fs::rename` fails (e.g. Windows existing target), remove `path` and retry once.
    pub retry_remove_on_rename_err: bool,
}

#[cfg(not(target_arch = "wasm32"))]
static ATOMIC_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically writes `bytes` to `path` via a sibling temporary file and rename.
///
/// Always cleans up the temporary file if opening, writing, syncing, or renaming fails.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_file_atomically(
    path: &Path,
    bytes: &[u8],
    options: AtomicWriteOptions,
) -> io::Result<()> {
    if options.create_parents
        && let Some(parent) = path.parent()
    {
        fs::create_dir_all(parent)?;
    }

    let seq = ATOMIC_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut temp_name = path.as_os_str().to_os_string();

    temp_name.push(format!(".tmp-{}-{seq}", process::id()));

    let temp_path = PathBuf::from(temp_name);

    let mut open_opts = OpenOptions::new();

    open_opts.write(true).create_new(true);

    #[cfg(unix)]
    if options.mode_0600 {
        use std::os::unix::fs::OpenOptionsExt;

        open_opts.mode(0o600);
    }

    let write_res = open_opts.open(&temp_path).and_then(|mut file| {
        file.write_all(bytes)?;

        if options.sync_all {
            file.sync_all()?;
        }

        Ok(())
    });

    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp_path);

        return Err(error);
    }

    if let Err(error) = fs::rename(&temp_path, path) {
        if options.retry_remove_on_rename_err {
            let _ = fs::remove_file(path);

            if let Err(retry_error) = fs::rename(&temp_path, path) {
                let _ = fs::remove_file(&temp_path);

                return Err(if retry_error.kind() == io::ErrorKind::NotFound {
                    error
                } else {
                    retry_error
                });
            }

            return Ok(());
        }

        let _ = fs::remove_file(&temp_path);

        return Err(error);
    }

    Ok(())
}

/// Returns whether `path` is a regular file with any Unix execute bit set (`0o111`).
#[cfg(not(any(windows, target_arch = "wasm32")))]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looks_like_svg_handles_case_bom_and_split_utf8() {
        assert!(looks_like_svg(
            b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"
        ));
        assert!(looks_like_svg(b"\xef\xbb\xbf  <SVG></SVG>"));
        assert!(looks_like_svg(b"<?XML version='1.0'?><SVG/>"));
        assert!(!looks_like_svg(b"\x89PNG\r\n\x1a\n"));

        // Split a 3-byte UTF-8 character across byte 512 inside a comment.
        let mut payload = b"<svg><!-- ".to_vec();

        payload.resize(511, b'a');
        payload.extend_from_slice("中".as_bytes());
        payload.extend_from_slice(b" --></svg>");

        assert!(looks_like_svg(&payload));
    }

    #[test]
    fn normalize_supported_image_media_type_normalizes_jpg() {
        assert_eq!(
            normalize_supported_image_media_type(" IMAGE/JPG "),
            Some("image/jpeg")
        );
        assert_eq!(
            normalize_supported_image_media_type("image/png"),
            Some("image/png")
        );
        assert_eq!(normalize_supported_image_media_type("image/svg+xml"), None);
    }

    #[test]
    fn safe_markdown_fence_exceeds_inner_backticks() {
        assert_eq!(safe_markdown_fence("hello"), "```");
        assert_eq!(safe_markdown_fence("before ```code``` after"), "````");
        assert_eq!(safe_markdown_fence("```` and ~~~~"), "`````");
    }
}
