//! Shared cross-crate utilities for serde, image/SVG sniffing, and Markdown fencing.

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
