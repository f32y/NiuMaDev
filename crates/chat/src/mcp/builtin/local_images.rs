//! Scans rendered HTML documents for contained local raster image references and inlines
//! validated PNG/JPEG/WebP/GIF files as base64 data URIs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use nmd_base::path::{
    is_network_or_device_path, is_windows_drive_path, starts_with_ignore_ascii_case,
};
use nmd_storage::blob_store::{MAX_IMAGE_BLOB_BYTES, sniff_image_media_type};
use nmd_storage::html_render_store::HTML_RENDER_MAX_ASSEMBLED_BYTES;

use super::html_render::open_contained_regular_file;

const MAX_LOCAL_IMAGES_PER_PAGE: usize = 32;

struct LocalImageMatch {
    start: usize,
    end: usize,
    path: String,
}

pub(super) fn inline_local_raster_images(
    html: &str,
    allowed_roots: &[PathBuf],
) -> Result<String, String> {
    let references = find_local_image_matches(html);

    if references.is_empty() {
        return Ok(html.to_string());
    }

    let mut unique_paths: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();

    for reference in &references {
        if seen.insert(reference.path.as_str()) {
            unique_paths.push(reference.path.as_str());
        }
    }

    if unique_paths.len() > MAX_LOCAL_IMAGES_PER_PAGE {
        return Err(format!(
            "HTML references too many local images (limit {MAX_LOCAL_IMAGES_PER_PAGE})."
        ));
    }

    let mut data_uri_by_path: HashMap<&str, String> = HashMap::with_capacity(unique_paths.len());
    let mut missing: Vec<&str> = Vec::new();

    for image_path in unique_paths {
        let not_allowed = format!("Local image could not be read: {image_path}");

        match open_contained_regular_file(
            image_path,
            allowed_roots,
            MAX_IMAGE_BLOB_BYTES,
            &not_allowed,
        ) {
            Ok((bytes, _)) => {
                let Some(mime) = sniff_image_media_type(&bytes) else {
                    missing.push(image_path);

                    continue;
                };

                if !matches!(
                    mime,
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                ) {
                    missing.push(image_path);

                    continue;
                }

                let encoded = BASE64_STANDARD.encode(&bytes);
                let data_uri = format!("data:{mime};base64,{encoded}");

                data_uri_by_path.insert(image_path, data_uri);
            }
            Err(err) if err.contains("size limit") => {
                return Err(err);
            }
            Err(_) => {
                missing.push(image_path);
            }
        }
    }

    if !missing.is_empty() {
        return Err(format!(
            "These local images could not be read or are not valid PNG/JPEG/WebP/GIF files inside the workspace: {}",
            missing.join(", ")
        ));
    }

    let mut assembled_bytes = html.len();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;

    for reference in &references {
        let Some(data_uri) = data_uri_by_path.get(reference.path.as_str()) else {
            continue;
        };

        let original_len = reference.end.saturating_sub(reference.start);

        assembled_bytes = assembled_bytes
            .saturating_add(data_uri.len())
            .saturating_sub(original_len);

        if assembled_bytes > HTML_RENDER_MAX_ASSEMBLED_BYTES {
            return Err(format!(
                "Assembled HTML with inlined images exceeds the {} MiB limit.",
                HTML_RENDER_MAX_ASSEMBLED_BYTES / (1024 * 1024)
            ));
        }

        out.push_str(&html[cursor..reference.start]);
        out.push_str(data_uri);

        cursor = reference.end;
    }

    out.push_str(&html[cursor..]);

    Ok(out)
}

/// Scans markup tags, `<style>`, and `<script>` blocks (skipping HTML comments and plain text
/// nodes) for quoted absolute local image paths or CSS `url(/path/to/img.png)` references.
fn find_local_image_matches(html: &str) -> Vec<LocalImageMatch> {
    let bytes = html.as_bytes();

    let mut matches = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<') else {
            break;
        };

        let pos = i + rel;

        // Skip HTML comments completely.
        if bytes[pos..].starts_with(b"<!--") {
            if let Some(end_rel) = bytes[pos + 4..].windows(3).position(|w| w == b"-->") {
                i = pos + 4 + end_rel + 3;
            } else {
                break;
            }

            continue;
        }

        // Find end of opening tag, respecting quotes.
        let mut tag_end = pos + 1;

        while tag_end < bytes.len() {
            match bytes[tag_end] {
                b'>' => break,
                b'"' | b'\'' => {
                    let quote = bytes[tag_end];

                    tag_end += 1;

                    while tag_end < bytes.len() && bytes[tag_end] != quote {
                        tag_end += 1;
                    }

                    if tag_end < bytes.len() {
                        tag_end += 1;
                    }
                }
                _ => tag_end += 1,
            }
        }

        let after_tag = (tag_end + 1).min(bytes.len());

        // Scan attributes inside this opening tag (decode HTML entities).
        if bytes.get(pos + 1).is_some_and(u8::is_ascii_alphabetic) {
            let mut name_end = pos + 2;

            while name_end < tag_end
                && (bytes[name_end].is_ascii_alphanumeric()
                    || matches!(bytes[name_end], b'-' | b':'))
            {
                name_end += 1;
            }

            let tag_name = &html[pos + 1..name_end];

            scan_local_image_refs_in_slice(html, name_end, tag_end, true, &mut matches);

            if tag_name.eq_ignore_ascii_case("script") || tag_name.eq_ignore_ascii_case("style") {
                let close_tag = format!("</{}", tag_name.to_ascii_lowercase());

                let content_end =
                    find_ascii_case_insensitive(html, after_tag, &close_tag).unwrap_or(bytes.len());

                scan_local_image_refs_in_slice(html, after_tag, content_end, false, &mut matches);

                i = bytes[content_end..]
                    .iter()
                    .position(|&b| b == b'>')
                    .map_or(bytes.len(), |r| content_end + r + 1);

                continue;
            }
        }

        i = after_tag;
    }

    matches
}

fn scan_local_image_refs_in_slice(
    html: &str,
    range_start: usize,
    range_end: usize,
    decode_html_entities: bool,
    out: &mut Vec<LocalImageMatch>,
) {
    const MAX_PATH_BYTES: usize = 2048;

    let bytes = html.as_bytes();

    let mut i = range_start;

    while i < range_end {
        let b = bytes[i];

        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            let content_start = i + 1;

            let mut end = content_start;

            while end < range_end
                && bytes[end] != quote
                && !matches!(bytes[end], b'\r' | b'\n')
                && end - content_start <= MAX_PATH_BYTES
            {
                end += 1;
            }

            if end < range_end && bytes[end] == quote {
                if let Some(normalized) =
                    normalize_local_image_candidate(&html[content_start..end], decode_html_entities)
                {
                    out.push(LocalImageMatch {
                        start: content_start,
                        end,
                        path: normalized,
                    });
                }

                i = end + 1;

                continue;
            }
        } else if (b == b'u' || b == b'U')
            && range_end - i >= 5
            && starts_with_ignore_ascii_case(&html[i..range_end], "url(")
        {
            let mut content_start = i + 4;

            while content_start < range_end && bytes[content_start].is_ascii_whitespace() {
                content_start += 1;
            }

            if content_start < range_end && !matches!(bytes[content_start], b'"' | b'\'' | b'`') {
                let mut end = content_start;

                while end < range_end
                    && !bytes[end].is_ascii_whitespace()
                    && !matches!(bytes[end], b')' | b'"' | b'\'' | b'`' | b'(')
                    && end - content_start <= MAX_PATH_BYTES
                {
                    end += 1;
                }

                let mut close = end;

                while close < range_end && bytes[close].is_ascii_whitespace() {
                    close += 1;
                }

                if close < range_end && bytes[close] == b')' {
                    if let Some(normalized) = normalize_local_image_candidate(
                        &html[content_start..end],
                        decode_html_entities,
                    ) {
                        out.push(LocalImageMatch {
                            start: content_start,
                            end,
                            path: normalized,
                        });
                    }

                    i = close + 1;

                    continue;
                }
            }
        }

        i += 1;
    }
}

fn normalize_local_image_candidate(raw: &str, decode_html_entities: bool) -> Option<String> {
    if raw.len() < 6 || raw.len() > 2048 {
        return None;
    }

    let is_abs_prefix = (raw.starts_with('/') && !raw.starts_with("//"))
        || (raw.len() >= 3 && is_windows_drive_path(raw));

    if !is_abs_prefix {
        return None;
    }

    let decoded = if decode_html_entities {
        decode_basic_html_attr(raw)
    } else {
        raw.to_string()
    };

    let normalized = unescape_windows_literal(&decoded);

    if is_network_or_device_path(&normalized) || !has_local_raster_image_ext(&normalized) {
        return None;
    }

    Some(normalized)
}

fn has_local_raster_image_ext(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };

    ext.eq_ignore_ascii_case("png")
        || ext.eq_ignore_ascii_case("jpg")
        || ext.eq_ignore_ascii_case("jpeg")
        || ext.eq_ignore_ascii_case("gif")
        || ext.eq_ignore_ascii_case("webp")
}

fn unescape_windows_literal(raw: &str) -> String {
    if is_windows_drive_path(raw) {
        raw.replace("\\\\", "\\")
    } else {
        raw.to_string()
    }
}

fn decode_basic_html_attr(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn find_ascii_case_insensitive(haystack: &str, from: usize, needle_lower: &str) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle = needle_lower.as_bytes();

    if needle.is_empty() || from + needle.len() > hay.len() {
        return None;
    }

    hay[from..]
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
        .map(|rel| from + rel)
}
