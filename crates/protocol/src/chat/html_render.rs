//! Shared protocol constants and tool-output extraction for built-in HTML render references.

use nmd_base::format::truncate_chars_plain;
use nmd_base::id::{HtmlRenderId, is_valid_sha256_hex};
use serde_json::Value;

use crate::chat::transcript::HtmlRenderRef;

pub const HTML_RENDER_MIN_HEIGHT: u32 = 80;
pub const HTML_RENDER_MAX_HEIGHT: u32 = 4000;
pub const HTML_RENDER_DEFAULT_HEIGHT: u32 = 360;
pub const HTML_RENDER_MAX_TITLE_LENGTH: usize = 200;

pub fn clamp_html_render_height(height: u32) -> u32 {
    height.clamp(HTML_RENDER_MIN_HEIGHT, HTML_RENDER_MAX_HEIGHT)
}

pub fn clamp_html_render_height_f64(height: f64) -> u32 {
    if !height.is_finite() {
        return HTML_RENDER_DEFAULT_HEIGHT;
    }
    clamp_html_render_height(height.round().max(0.0) as u32)
}

pub fn is_builtin_html_render_tool_name(name: &str) -> bool {
    let trimmed = name.trim();
    let lower = trimmed.to_ascii_lowercase();

    if lower == "html_render" {
        return true;
    }

    lower
        .strip_suffix("html_render")
        .is_some_and(|prefix| prefix.ends_with(['_', '/', '.', ':', '-']))
}

pub fn parse_html_render_ref(value: &Value) -> Option<HtmlRenderRef> {
    let object = value.as_object()?;
    let render_id = object.get("renderId")?.as_str()?;

    if !is_valid_sha256_hex(render_id) {
        return None;
    }

    let raw_title = object.get("title")?.as_str()?;
    let raw_height = object.get("height")?.as_f64()?;

    if !raw_height.is_finite() {
        return None;
    }

    let byte_length = object.get("byteLength")?.as_u64()?;
    let clean_title = truncate_chars_plain(raw_title.trim(), HTML_RENDER_MAX_TITLE_LENGTH);

    let title = if clean_title.is_empty() {
        "HTML".to_string()
    } else {
        clean_title
    };

    Some(HtmlRenderRef {
        render_id: HtmlRenderId::from(render_id),
        title,
        height: clamp_html_render_height(raw_height.round().max(0.0) as u32),
        byte_length,
    })
}

pub fn extract_html_render_ref_from_tool_output(output_text: &str) -> Option<HtmlRenderRef> {
    if !output_text.contains("\"htmlRender\"") {
        return None;
    }

    let try_parse = |candidate: &str| -> Option<HtmlRenderRef> {
        let parsed: Value = serde_json::from_str(candidate).ok()?;
        let render = parsed.get("htmlRender")?;
        parse_html_render_ref(render)
    };

    let trimmed = output_text.trim();

    if let Some(found) = try_parse(trimmed) {
        return Some(found);
    }

    let first_brace = trimmed.find('{')?;
    let last_brace = trimmed.rfind('}')?;

    if last_brace > first_brace {
        return try_parse(&trimmed[first_brace..=last_brace]);
    }

    None
}
