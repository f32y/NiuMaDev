//! `html_render` tool schema, workspace root containment, and HTML document validation.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{env, fs};

use nmd_base::path::{is_network_or_device_path, strip_ascii_prefix};
use nmd_html_render::{
    HTML_RENDER_TOOL_DESCRIPTION, find_viewport_height_unit, inject_html_render_bootstrap,
};
use nmd_protocol::chat::{
    HTML_RENDER_DEFAULT_HEIGHT, HTML_RENDER_MAX_HEIGHT, HTML_RENDER_MAX_TITLE_LENGTH,
    HTML_RENDER_MIN_HEIGHT, HtmlRenderRef, clamp_html_render_height,
};
use nmd_storage::html_render_store::HtmlRenderStore;
use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::{Map, Value, json};

use crate::builtin::BuiltinMcpGrant;
use crate::builtin::local_images::inline_local_raster_images;

pub const HTML_RENDER_TOOL_NAME: &str = "html_render";
pub const HTML_RENDER_MAX_SOURCE_BYTES: usize = 512 * 1024;

pub fn html_render_tool_definition() -> Tool {
    let schema_value = json!({
        "type": "object",
        "properties": {
            "title": {
                "type": "string",
                "minLength": 1,
                "maxLength": HTML_RENDER_MAX_TITLE_LENGTH,
                "description": "Short descriptive title for the rendered visual."
            },
            "html": {
                "type": "string",
                "minLength": 1,
                "maxLength": HTML_RENDER_MAX_SOURCE_BYTES,
                "description": "Complete self-contained HTML document (<= 512 KiB). Preferred over path."
            },
            "path": {
                "type": "string",
                "description": "Absolute path to a local .html file inside the workspace or temp directory."
            },
            "height": {
                "type": "integer",
                "minimum": HTML_RENDER_MIN_HEIGHT,
                "maximum": HTML_RENDER_MAX_HEIGHT,
                "default": HTML_RENDER_DEFAULT_HEIGHT,
                "description": "Initial frame height in CSS pixels."
            }
        },
        "required": ["title"],
        "additionalProperties": false
    });

    let input_schema: JsonObject = match schema_value {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    };

    let mut tool = Tool::new(
        HTML_RENDER_TOOL_NAME,
        HTML_RENDER_TOOL_DESCRIPTION,
        Arc::new(input_schema),
    );
    tool.title = Some("Render HTML".to_string());

    tool.annotations = Some(
        ToolAnnotations::with_title("Render HTML")
            .read_only(true)
            .destructive(false)
            .idempotent(false)
            .open_world(false),
    );

    tool
}

pub(super) fn execute_html_render(
    args: &Map<String, Value>,
    grant: &BuiltinMcpGrant,
    html_renders: &HtmlRenderStore,
) -> Result<HtmlRenderRef, String> {
    let extra_roots = [env::temp_dir()];
    execute_html_render_with_extra_roots(args, grant, html_renders, &extra_roots)
}

pub(super) fn execute_html_render_with_extra_roots(
    args: &Map<String, Value>,
    grant: &BuiltinMcpGrant,
    html_renders: &HtmlRenderStore,
    extra_roots: &[PathBuf],
) -> Result<HtmlRenderRef, String> {
    let raw_title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");

    if raw_title.is_empty() {
        return Err("`title` must be a non-empty string.".to_string());
    }

    let title: String = raw_title
        .chars()
        .take(HTML_RENDER_MAX_TITLE_LENGTH)
        .collect();

    let height = args
        .get("height")
        .and_then(Value::as_f64)
        .filter(|val| val.is_finite() && *val >= 0.0)
        .map(|val| clamp_html_render_height(val.round() as u32))
        .unwrap_or(HTML_RENDER_DEFAULT_HEIGHT);

    let inline_html = args.get("html").and_then(Value::as_str);
    let file_path = args.get("path").and_then(Value::as_str);

    let allowed_roots = resolve_canonical_roots(&grant.workspace_roots, extra_roots);

    let html_source = match (inline_html, file_path) {
        (Some(_), Some(_)) => {
            return Err("Provide either `html` or `path`, not both.".to_string());
        }
        (None, None) => {
            return Err("Provide either inline `html` or a `.html` file `path`.".to_string());
        }
        (Some(raw_html), None) => {
            if raw_html.trim().is_empty() || raw_html.contains('\0') {
                return Err(
                    "HTML input must be non-empty UTF-8 text without NUL bytes.".to_string()
                );
            }
            if raw_html.len() > HTML_RENDER_MAX_SOURCE_BYTES {
                return Err(format!(
                    "`html` exceeds the {} KiB size limit.",
                    HTML_RENDER_MAX_SOURCE_BYTES / 1024
                ));
            }

            raw_html.to_string()
        }
        (None, Some(raw_path)) => read_allowed_html_file(raw_path, grant, &allowed_roots)?,
    };

    if let Some(forbidden_unit) = find_viewport_height_unit(&html_source) {
        return Err(format!(
            "Viewport height unit \"{forbidden_unit}\" is not allowed because the inline frame auto-sizes to its content. Use content height or fixed pixel heights instead."
        ));
    }

    // Inject bootstrap before inlining local images so `<head>` scanning skips large base64 data.
    let bootstrapped = inject_html_render_bootstrap(&html_source);
    let assembled = inline_local_raster_images(&bootstrapped, &allowed_roots)?;
    let put_result = html_renders
        .put(&assembled)
        .map_err(|error| error.to_string())?;

    Ok(HtmlRenderRef {
        render_id: put_result.render_id,
        title,
        height,
        byte_length: put_result.byte_length,
    })
}

fn resolve_canonical_roots(workspace_roots: &[PathBuf], extra_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut canonical = Vec::with_capacity(workspace_roots.len() + extra_roots.len());
    let mut seen: HashSet<String> = HashSet::new();

    for root in workspace_roots.iter().chain(extra_roots.iter()) {
        let raw = root.to_string_lossy();

        if raw.trim().is_empty() || is_network_or_device_path(raw.as_ref()) {
            continue;
        }

        if let Ok(resolved) = fs::canonicalize(root) {
            let key = if cfg!(windows) {
                resolved.to_string_lossy().to_lowercase()
            } else {
                resolved.to_string_lossy().into_owned()
            };

            if seen.insert(key) {
                canonical.push(resolved);
            }
        }
    }

    canonical
}

pub(super) fn open_contained_regular_file(
    raw_path: &str,
    allowed_roots: &[PathBuf],
    max_bytes: usize,
    not_allowed_msg: &str,
) -> Result<(Vec<u8>, PathBuf), String> {
    let trimmed = raw_path.trim();

    if trimmed.is_empty() || is_network_or_device_path(trimmed) {
        return Err(not_allowed_msg.to_string());
    }

    let candidate = Path::new(trimmed);

    if !candidate.is_absolute() {
        return Err(not_allowed_msg.to_string());
    }

    let initial_meta = fs::symlink_metadata(candidate).map_err(|_| not_allowed_msg.to_string())?;

    if initial_meta.file_type().is_symlink() || !initial_meta.is_file() {
        return Err(not_allowed_msg.to_string());
    }

    let canonical = fs::canonicalize(candidate).map_err(|_| not_allowed_msg.to_string())?;

    if !allowed_roots.iter().any(|root| canonical.starts_with(root)) {
        return Err(not_allowed_msg.to_string());
    }

    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        open_opts.custom_flags(libc::O_NOFOLLOW);
    }

    let file = open_opts
        .open(&canonical)
        .map_err(|_| not_allowed_msg.to_string())?;
    let opened_meta = file.metadata().map_err(|_| not_allowed_msg.to_string())?;

    if !opened_meta.is_file() || opened_meta.len() == 0 {
        return Err(not_allowed_msg.to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        // Reject hard links (`nlink != 1`) and verify post-open identity to defeat symlink swaps.
        if opened_meta.nlink() != 1 {
            return Err(not_allowed_msg.to_string());
        }

        let current_meta =
            fs::symlink_metadata(&canonical).map_err(|_| not_allowed_msg.to_string())?;

        if current_meta.file_type().is_symlink()
            || current_meta.dev() != opened_meta.dev()
            || current_meta.ino() != opened_meta.ino()
        {
            return Err(not_allowed_msg.to_string());
        }
    }

    if opened_meta.len() as usize > max_bytes {
        return Err(format!(
            "File exceeds the {} KiB size limit.",
            max_bytes / 1024
        ));
    }

    let mut bytes = Vec::with_capacity((opened_meta.len() as usize).min(max_bytes + 1));
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| not_allowed_msg.to_string())?;

    if bytes.len() > max_bytes {
        return Err(format!(
            "File exceeds the {} KiB size limit.",
            max_bytes / 1024
        ));
    }

    Ok((bytes, canonical))
}

fn read_allowed_html_file(
    raw_path: &str,
    grant: &BuiltinMcpGrant,
    allowed_roots: &[PathBuf],
) -> Result<String, String> {
    if !grant.allow_file_read {
        return Err("Reading local HTML files is disabled in read-only mode.".to_string());
    }

    let unreadable_msg = "Pass a readable absolute .html file inside the workspace or temp directory starting with <!doctype html> or <html>, or pass inline html instead.";

    let is_html_ext = |path: &Path| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
    };

    if !is_html_ext(Path::new(raw_path.trim())) {
        return Err(unreadable_msg.to_string());
    }

    let (bytes, canonical) = open_contained_regular_file(
        raw_path,
        allowed_roots,
        HTML_RENDER_MAX_SOURCE_BYTES,
        unreadable_msg,
    )?;

    if !is_html_ext(&canonical) || bytes.contains(&0) {
        return Err(unreadable_msg.to_string());
    }

    let html = String::from_utf8(bytes).map_err(|_| unreadable_msg.to_string())?;

    if !starts_like_html_document(&html) {
        return Err(unreadable_msg.to_string());
    }

    Ok(html)
}

fn starts_like_html_document(html: &str) -> bool {
    let trimmed = html.trim_start();

    if let Some(rest) = strip_ascii_prefix(trimmed, "<!doctype") {
        let after_ws = rest.trim_start();
        return strip_ascii_prefix(after_ws, "html").is_some_and(|tail| {
            tail.as_bytes()
                .first()
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>')
        });
    }

    strip_ascii_prefix(trimmed, "<html").is_some_and(|tail| {
        tail.as_bytes()
            .first()
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>')
    })
}
