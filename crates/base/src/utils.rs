//! Shared cross-crate utilities for serde, image/SVG sniffing, and Markdown fencing.

#[cfg(feature = "schemars")]
use std::borrow::Cow;
use std::ops::Deref;

#[cfg(feature = "schemars")]
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Three-state patch value distinguishing an omitted field (`Unchanged`), an explicit clear
/// (`Clear`, serialized as JSON `null`), and a replacement value (`Set(T)`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FieldPatch<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> FieldPatch<T> {
    /// Converts an `Option<T>` into `FieldPatch::Set(value)` or `FieldPatch::Clear`.
    pub fn from_option(value: Option<T>) -> Self {
        match value {
            Some(value) => Self::Set(value),
            None => Self::Clear,
        }
    }

    /// Returns `FieldPatch::Clear` when `clear` is `true`, otherwise `FieldPatch::Unchanged`.
    pub fn clear_if(clear: bool) -> Self {
        if clear { Self::Clear } else { Self::Unchanged }
    }

    /// Returns `Some(value)` when `Set(value)`, or `None` when `Unchanged` or `Clear`.
    pub fn into_set(self) -> Option<T> {
        match self {
            Self::Set(value) => Some(value),
            Self::Unchanged | Self::Clear => None,
        }
    }

    /// Returns `true` when the field should remain unmodified (used by serde `skip_serializing_if`).
    pub fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }

    /// Returns `true` when the patch modifies the field (`Clear` or `Set`).
    pub fn is_changed(&self) -> bool {
        !self.is_unchanged()
    }

    /// Borrows the inner value while preserving the patch state.
    pub fn as_ref(&self) -> FieldPatch<&T> {
        match self {
            Self::Unchanged => FieldPatch::Unchanged,
            Self::Clear => FieldPatch::Clear,
            Self::Set(value) => FieldPatch::Set(value),
        }
    }

    /// Dereferences the inner value while preserving the patch state.
    pub fn as_deref(&self) -> FieldPatch<&T::Target>
    where
        T: Deref,
    {
        match self {
            Self::Unchanged => FieldPatch::Unchanged,
            Self::Clear => FieldPatch::Clear,
            Self::Set(value) => FieldPatch::Set(value.deref()),
        }
    }

    /// Transforms the inner value when `Set`, leaving `Unchanged` and `Clear` untouched.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> FieldPatch<U> {
        match self {
            Self::Unchanged => FieldPatch::Unchanged,
            Self::Clear => FieldPatch::Clear,
            Self::Set(value) => FieldPatch::Set(f(value)),
        }
    }

    /// Applies this patch in place to an `Option<T>` target.
    pub fn apply_to(self, target: &mut Option<T>) {
        match self {
            Self::Unchanged => {}
            Self::Clear => *target = None,
            Self::Set(value) => *target = Some(value),
        }
    }

    /// Applies this patch in place to an `Option<T>` target, normalizing `Set(value)` via `f`.
    pub fn apply_map(self, target: &mut Option<T>, f: impl FnOnce(T) -> Option<T>) {
        match self {
            Self::Unchanged => {}
            Self::Clear => *target = None,
            Self::Set(value) => *target = f(value),
        }
    }
}

impl<T: Serialize> Serialize for FieldPatch<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Set(value) => value.serialize(serializer),
            Self::Unchanged | Self::Clear => serializer.serialize_none(),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FieldPatch<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Option::<T>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Set(value)),
            None => Ok(Self::Clear),
        }
    }
}

#[cfg(feature = "schemars")]
impl<T: JsonSchema> JsonSchema for FieldPatch<T> {
    fn schema_name() -> Cow<'static, str> {
        Option::<T>::schema_name()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        Option::<T>::json_schema(generator)
    }

    fn inline_schema() -> bool {
        true
    }
}

/// Serde `skip_serializing_if` predicate for default-false boolean fields.
pub fn is_false(value: &bool) -> bool {
    !*value
}

/// Serde default helper returning `true`.
pub fn default_true() -> bool {
    true
}

/// Constant-time equality comparison for secret tokens and HMAC tags.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut diff = 0u8;

    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }

    diff == 0
}

/// Sniffs PNG, JPEG, WebP, or GIF magic headers from raw bytes.
pub fn sniff_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xff, 0xd8, 0xff] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }

    None
}

/// Maps a lowercase/mixed-case image file extension (without leading dot) to its MIME type.
pub fn image_media_type_from_ext(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "svg" => Some("image/svg+xml"),
        "bmp" => Some("image/bmp"),
        "tif" | "tiff" => Some("image/tiff"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

/// Returns whether `path` ends with a supported local raster image extension (PNG/JPEG/WebP/GIF).
pub fn has_raster_image_extension(path: &str) -> bool {
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };

    image_media_type_from_ext(ext)
        .and_then(normalize_supported_image_media_type)
        .is_some()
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
    fn field_patch_serde_distinguishes_omitted_null_and_value() {
        #[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        struct SamplePatch {
            #[serde(default, skip_serializing_if = "FieldPatch::is_unchanged")]
            value: FieldPatch<String>,
        }

        let unchanged: SamplePatch = serde_json::from_str("{}").expect("parse omitted");
        assert_eq!(unchanged.value, FieldPatch::Unchanged);
        assert_eq!(
            serde_json::to_string(&unchanged).expect("serialize unchanged"),
            "{}"
        );

        let cleared: SamplePatch = serde_json::from_str(r#"{"value":null}"#).expect("parse null");
        assert_eq!(cleared.value, FieldPatch::Clear);
        assert_eq!(
            serde_json::to_string(&cleared).expect("serialize clear"),
            r#"{"value":null}"#
        );
        let set: SamplePatch = serde_json::from_str(r#"{"value":"hello"}"#).expect("parse value");
        assert_eq!(set.value, FieldPatch::Set("hello".to_string()));
        assert_eq!(
            serde_json::to_string(&set).expect("serialize set"),
            r#"{"value":"hello"}"#
        );
    }

    #[test]
    fn safe_markdown_fence_exceeds_inner_backticks() {
        assert_eq!(safe_markdown_fence("hello"), "```");
        assert_eq!(safe_markdown_fence("before ```code``` after"), "````");
        assert_eq!(safe_markdown_fence("```` and ~~~~"), "`````");
    }
}
