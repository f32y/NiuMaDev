//! Built-in HTML render artifact parsing, sandbox CSP/URL policy, bootstrap injection,
//! viewport-height validation, bridge protocol parsing, and auto-resize height governor.

use std::fmt::Write as _;

use nmd_base::format::truncate_chars_plain;
use nmd_base::id::{HtmlRenderId, is_valid_sha256_hex};
use nmd_base::path::{starts_with_ignore_ascii_case, strip_ascii_prefix};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::transcript::HtmlRenderRef;

pub const HTML_RENDER_SCHEME: &str = "nmd-html";
pub const HTML_RENDER_HOST: &str = "render";

pub const HTML_RENDER_MIN_HEIGHT: u32 = 80;
pub const HTML_RENDER_MAX_HEIGHT: u32 = 4000;
pub const HTML_RENDER_DEFAULT_HEIGHT: u32 = 360;
pub const HTML_RENDER_MAX_TITLE_LENGTH: usize = 200;

pub const HTML_RENDER_SCRIPT_CDN_ORIGINS: &[&str] = &[
    "https://cdn.jsdelivr.net",
    "https://unpkg.com",
    "https://cdnjs.cloudflare.com",
    "https://esm.sh",
];

pub const HTML_RENDER_STYLE_CDN_ORIGINS: &[&str] = &[
    "https://cdn.jsdelivr.net",
    "https://unpkg.com",
    "https://cdnjs.cloudflare.com",
    "https://esm.sh",
    "https://fonts.googleapis.com",
];

pub const HTML_RENDER_FONT_CDN_ORIGINS: &[&str] = &[
    "https://cdn.jsdelivr.net",
    "https://unpkg.com",
    "https://cdnjs.cloudflare.com",
    "https://esm.sh",
    "https://fonts.googleapis.com",
    "https://fonts.gstatic.com",
];

/// HTTP response CSP enforced on `nmd-html://render/<sha256>` documents.
///
/// Enforces an opaque-origin sandbox, disables network egress (`connect-src 'none'`,
/// `form-action 'none'`, `frame-src 'none'`), restricts images to `data:`/`blob:`,
/// and permits scripts/styles/fonts only from inline blocks or the curated CDN allowlist.
pub const HTML_RENDER_DOCUMENT_CSP: &str = concat!(
    "sandbox allow-scripts allow-forms; ",
    "default-src 'none'; ",
    "script-src 'unsafe-inline' https://cdn.jsdelivr.net https://unpkg.com https://cdnjs.cloudflare.com https://esm.sh; ",
    "style-src 'unsafe-inline' https://cdn.jsdelivr.net https://unpkg.com https://cdnjs.cloudflare.com https://esm.sh https://fonts.googleapis.com; ",
    "font-src data: https://cdn.jsdelivr.net https://unpkg.com https://cdnjs.cloudflare.com https://esm.sh https://fonts.googleapis.com https://fonts.gstatic.com; ",
    "img-src data: blob:; ",
    "connect-src 'none'; ",
    "frame-src 'none'; ",
    "child-src 'none'; ",
    "worker-src 'none'; ",
    "object-src 'none'; ",
    "media-src 'none'; ",
    "manifest-src 'none'; ",
    "form-action 'none'; ",
    "base-uri 'none'"
);

/// Standard HTTP response headers returned by custom-scheme handlers serving sandboxed renders.
pub const HTML_RENDER_RESPONSE_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "text/html; charset=utf-8"),
    ("Content-Security-Policy", HTML_RENDER_DOCUMENT_CSP),
    ("X-Content-Type-Options", "nosniff"),
    ("Referrer-Policy", "no-referrer"),
    ("Cache-Control", "private, max-age=3600"),
];

pub const HTML_RENDER_LAYOUT_GUIDE: &str = "Use fluid widths within the conversation column without outer page chrome, extra body padding, or fixed viewport height units. Do not use vh, svh, lvh, dvh, vb, or vmax units or height:100% on html/body; both are rejected or trigger resize loops. Give charts explicit pixel heights and let content determine total height.";

pub const HTML_RENDER_THEME_GUIDE: &str = "Style against theme CSS variables on :root instead of fixed colors: --background, --foreground, --card, --card-foreground, --muted, --muted-foreground, --border, --accent, --accent-foreground, --primary, --primary-foreground, --destructive, --warning, --success, --code-background, --chart-1 through --chart-6, --radius, --font-sans, --font-mono. The host base stylesheet sets page background, foreground text, and font.";

pub const HTML_RENDER_CDN_GUIDE: &str = "Libraries and fonts may load only from https://cdn.jsdelivr.net, https://unpkg.com, https://cdnjs.cloudflare.com, https://esm.sh, https://fonts.googleapis.com, https://fonts.gstatic.com. Network fetch/XHR/WebSocket and remote <img> URLs are blocked by CSP. Local PNG/JPEG/WebP/GIF absolute paths inside the workspace are automatically inlined as data: URLs.";

pub const HTML_RENDER_TOOL_DESCRIPTION: &str = concat!(
    "Render a self-contained HTML page (chart, diagram, comparison table, report, interactive widget, or UI mockup) inline in the conversation stream. ",
    "Pass either inline `html` (preferred, <= 512 KiB) or `path` (absolute `.html` file inside the workspace or temp directory when not in read-only mode). ",
    "Do not duplicate or restate the full visual in your text reply. ",
    "Use fluid widths within the conversation column without outer page chrome, extra body padding, or fixed viewport height units. ",
    "Do not use vh, svh, lvh, dvh, vb, or vmax units or height:100% on html/body; both are rejected or trigger resize loops. ",
    "Give charts explicit pixel heights and let content determine total height. ",
    "Style against theme CSS variables on :root instead of fixed colors: --background, --foreground, --card, --card-foreground, --muted, --muted-foreground, --border, --accent, --accent-foreground, --primary, --primary-foreground, --destructive, --warning, --success, --code-background, --chart-1 through --chart-6, --radius, --font-sans, --font-mono. ",
    "The host base stylesheet sets page background, foreground text, and font. ",
    "Libraries and fonts may load only from https://cdn.jsdelivr.net, https://unpkg.com, https://cdnjs.cloudflare.com, https://esm.sh, https://fonts.googleapis.com, https://fonts.gstatic.com. ",
    "Network fetch/XHR/WebSocket and remote <img> URLs are blocked by CSP. ",
    "Local PNG/JPEG/WebP/GIF absolute paths inside the workspace are automatically inlined as data: URLs."
);

const SIZE_CHANGED_METHOD: &str = "nmd/html-size";
const LEGACY_SIZE_CHANGED_METHOD: &str = "nmt/html-size";
const OPEN_LINK_METHOD: &str = "nmd/html-open-link";
const LEGACY_OPEN_LINK_METHOD: &str = "nmt/html-open-link";
const OPEN_IMAGE_METHOD: &str = "nmd/html-open-image";
const LEGACY_OPEN_IMAGE_METHOD: &str = "nmt/html-open-image";
const THEME_UPDATE_METHOD: &str = "nmd/html-theme";
const LEGACY_THEME_UPDATE_METHOD: &str = "nmt/html-theme";
const THEME_FRAGMENT_KEY: &str = "nmd-theme";
const LEGACY_THEME_FRAGMENT_KEY: &str = "nmt-theme";
const CONTAIN_SCROLL_FRAGMENT_KEY: &str = "nmd-contain-scroll";
const MAX_LINK_URL_LENGTH: usize = 2048;
const MAX_GALLERY_IMAGES: usize = 64;

const DEFAULT_SANS_FONT: &str = r#"-apple-system, BlinkMacSystemFont, "Segoe UI", "Inter", "PingFang SC", "Microsoft YaHei", system-ui, sans-serif"#;

const DEFAULT_MONO_FONT: &str =
    r#""SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace"#;

const DEFAULT_LIGHT_VARIABLES: &[(&str, &str)] = &[
    ("--background", "#ffffff"),
    ("--foreground", "#111827"),
    ("--card", "#f7f8fa"),
    ("--card-foreground", "#111827"),
    ("--muted", "#f3f4f6"),
    ("--muted-foreground", "#6b7280"),
    ("--border", "#e5e7eb"),
    ("--ring", "#2563eb"),
    ("--primary", "#2563eb"),
    ("--primary-foreground", "#ffffff"),
    ("--accent", "#2563eb"),
    ("--accent-foreground", "#ffffff"),
    ("--destructive", "#dc2626"),
    ("--warning", "#d97706"),
    ("--success", "#16a34a"),
    ("--code-background", "#f7f8fa"),
    ("--chart-1", "#2563eb"),
    ("--chart-2", "#0d9488"),
    ("--chart-3", "#d97706"),
    ("--chart-4", "#9333ea"),
    ("--chart-5", "#e11d48"),
    ("--chart-6", "#65a30d"),
    ("--radius", "0.5rem"),
    ("--font-sans", DEFAULT_SANS_FONT),
    ("--font-mono", DEFAULT_MONO_FONT),
];

const DEFAULT_DARK_VARIABLES: &[(&str, &str)] = &[
    ("--background", "#0e1015"),
    ("--foreground", "#eef1f7"),
    ("--card", "#171b24"),
    ("--card-foreground", "#eef1f7"),
    ("--muted", "#1e2430"),
    ("--muted-foreground", "#98a2b3"),
    ("--border", "#262d3d"),
    ("--ring", "#3b82f6"),
    ("--primary", "#3b82f6"),
    ("--primary-foreground", "#ffffff"),
    ("--accent", "#3b82f6"),
    ("--accent-foreground", "#ffffff"),
    ("--destructive", "#ef4444"),
    ("--warning", "#f59e0b"),
    ("--success", "#22c55e"),
    ("--code-background", "#13161d"),
    ("--chart-1", "#3b82f6"),
    ("--chart-2", "#2dd4bf"),
    ("--chart-3", "#fbbf24"),
    ("--chart-4", "#c084fc"),
    ("--chart-5", "#fb7185"),
    ("--chart-6", "#a3e635"),
    ("--radius", "0.5rem"),
    ("--font-sans", DEFAULT_SANS_FONT),
    ("--font-mono", DEFAULT_MONO_FONT),
];

const BASE_CSS: &str = concat!(
    "html{box-sizing:border-box;padding:8px;background:var(--background);color:var(--foreground);",
    "font-family:var(--font-sans);font-size:14px;line-height:1.5;-webkit-font-smoothing:antialiased;scrollbar-width:none}",
    "html::-webkit-scrollbar{display:none}body{margin:0}code,kbd,pre,samp{font-family:var(--font-mono)}",
    ":where(:focus-visible){outline:2px solid var(--ring);outline-offset:-2px}",
    ":where(img:not(a[href] img,button img)){cursor:zoom-in}"
);

const CONTAINED_SCROLL_INTO_VIEW: &str = r#"Element.prototype.scrollIntoView=function(v){var o=v!==null&&(typeof v==="object"||typeof v==="function")?v:{block:v===undefined||v===null||v?"start":"end"},B=o.block||"start",I=o.inline||"nearest",H=o.behavior||"auto",m=function(z){return parseFloat(z)||0;},g=getComputedStyle(this),r=this.getBoundingClientRect(),t=r.top-m(g.scrollMarginTop),b=r.bottom+m(g.scrollMarginBottom),l=r.left-m(g.scrollMarginLeft),R=r.right+m(g.scrollMarginRight),x=0,y=0,e=this,f=g.position==="fixed",d=function(a,z,lo,hi,k){var L=z-a>hi-lo;return k==="start"?a-lo:k==="end"?z-hi:k==="center"?(a+z-lo-hi)/2:a<lo&&z>hi?0:a<lo?L?z-hi:a-lo:z>hi?L?a-lo:z-hi:0;},w=function(top,left,c,s,go){var p=function(n){return m(s["scrollPadding"+n]);},n=s.direction==="rtl"?c.clientWidth-c.scrollWidth:0,dy=d(t-y,b-y,top+p("Top"),top+c.clientHeight-p("Bottom"),B),dx=d(l-x,R-x,left+p("Left"),left+c.clientWidth-p("Right"),I);dy=Math.max(-c.scrollTop,Math.min(c.scrollHeight-c.clientHeight-c.scrollTop,dy));dx=Math.max(n-c.scrollLeft,Math.min(n+c.scrollWidth-c.clientWidth-c.scrollLeft,dx));if(dx||dy)go({left:dx,top:dy,behavior:H});x+=dx;y+=dy;},u=document.scrollingElement||document.documentElement;while(!f){e=e.parentElement||(e.getRootNode&&e.getRootNode().host);if(!e)break;if(e===u||e===document.documentElement)continue;var h=getComputedStyle(document.documentElement),s=getComputedStyle(e),c=e.getBoundingClientRect();if(e===document.body&&h.overflowX+h.overflowY==="visiblevisible")continue;if(/auto|scroll|hidden/.test(s.overflowX+s.overflowY))w(c.top+e.clientTop,c.left+e.clientLeft,e,s,e.scrollBy.bind(e));f=s.position==="fixed";}if(!f)w(0,0,u,getComputedStyle(u),window.scrollBy.bind(window));};"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HtmlRenderAppearance {
    Light,
    Dark,
}

impl HtmlRenderAppearance {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// Host color-scheme and CSS custom properties synchronized into sandboxed HTML frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlRenderTheme {
    pub appearance: HtmlRenderAppearance,
    pub variables: Vec<(String, String)>,
}

impl HtmlRenderTheme {
    pub fn to_json_value(&self) -> Value {
        let mut vars = Map::with_capacity(self.variables.len());

        for (key, value) in &self.variables {
            if is_valid_css_var_name(key) {
                let clean = sanitize_css_var_value(value);

                if !clean.is_empty() {
                    vars.insert(key.clone(), Value::String(clean));
                }
            }
        }

        let mut root = Map::with_capacity(2);

        root.insert(
            "appearance".to_string(),
            Value::String(self.appearance.as_str().to_string()),
        );

        root.insert("variables".to_string(), Value::Object(vars));

        Value::Object(root)
    }

    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&self.to_json_value()).unwrap_or_else(|_| "{}".to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HtmlRenderRequestError {
    BadUrl,
    UnknownHost,
    InvalidRenderId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlBridgeImageItem {
    pub src: String,
    pub name: String,
}

/// Validated message posted from the injected bootstrap script inside an HTML preview frame.
#[derive(Clone, Debug, PartialEq)]
pub enum HtmlBridgeMessage {
    SizeChanged {
        height: f64,
    },
    OpenLink {
        url: String,
    },
    OpenImage {
        images: Vec<HtmlBridgeImageItem>,
        index: usize,
    },
}

pub fn clamp_html_render_height(height: u32) -> u32 {
    height.clamp(HTML_RENDER_MIN_HEIGHT, HTML_RENDER_MAX_HEIGHT)
}

pub fn clamp_html_render_height_f64(height: f64) -> u32 {
    if !height.is_finite() {
        return HTML_RENDER_DEFAULT_HEIGHT;
    }

    clamp_html_render_height(height.round().max(0.0) as u32)
}

pub fn html_render_url(render_id: &str) -> String {
    format!("{HTML_RENDER_SCHEME}://{HTML_RENDER_HOST}/{render_id}")
}

/// Parses `nmd-html://render/<sha256>` (ignoring optional `#fragment` / `?query`) with strict
/// scheme, host, and 64-char hex SHA-256 validation.
pub fn parse_html_render_request_url(
    raw_url: &str,
) -> Result<HtmlRenderId, HtmlRenderRequestError> {
    let trimmed = raw_url.trim();
    let without_fragment = trimmed.split('#').next().unwrap_or("");
    let without_query = without_fragment.split('?').next().unwrap_or("");

    let Some(rest) = strip_ascii_prefix(without_query, &format!("{HTML_RENDER_SCHEME}://")) else {
        return Err(HtmlRenderRequestError::BadUrl);
    };

    let (host, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };

    if !host.eq_ignore_ascii_case(HTML_RENDER_HOST) {
        return Err(HtmlRenderRequestError::UnknownHost);
    }

    let Some(render_id) = path.strip_prefix('/') else {
        return Err(HtmlRenderRequestError::InvalidRenderId);
    };

    if !is_valid_sha256_hex(render_id) {
        return Err(HtmlRenderRequestError::InvalidRenderId);
    }

    Ok(HtmlRenderId::from(render_id))
}

/// Returns true when a navigation target stays on the expected sandboxed render document
/// (either the exact initial URL or a same-document `#fragment` navigation).
pub fn is_allowed_html_frame_navigation(
    expected_render_id: &HtmlRenderId,
    destination_url: &str,
    initial_load_pending: bool,
) -> bool {
    let Ok(parsed_id) = parse_html_render_request_url(destination_url) else {
        return false;
    };

    if &parsed_id != expected_render_id {
        return false;
    }

    if initial_load_pending {
        return true;
    }

    destination_url.contains('#')
}

/// Encodes an initial theme payload into the URL `#fragment` so the injected bootstrap script
/// applies host colors before first paint without flashing a mismatched background.
pub fn html_render_theme_fragment(theme: &HtmlRenderTheme, contain_scroll: bool) -> String {
    let encoded = percent_encode_uri_component(&theme.to_json_string());

    if contain_scroll {
        format!("#{THEME_FRAGMENT_KEY}={encoded}&{CONTAIN_SCROLL_FRAGMENT_KEY}")
    } else {
        format!("#{THEME_FRAGMENT_KEY}={encoded}")
    }
}

/// Builds a lightweight JS call that hot-updates host theme CSS variables without reloading the
/// document or losing interactive widget state.
pub fn html_render_theme_update_script(theme: &HtmlRenderTheme) -> String {
    let json = escape_json_for_inline_js(&theme.to_json_string());

    format!("window.__nmdApplyTheme&&window.__nmdApplyTheme({json});")
}

/// Builds a JSON-RPC 2.0 `nmd/html-theme` payload suitable for `postMessage` transports.
pub fn html_render_theme_message(theme: &HtmlRenderTheme) -> Value {
    let mut obj = Map::with_capacity(3);

    obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));

    obj.insert(
        "method".to_string(),
        Value::String(THEME_UPDATE_METHOD.to_string()),
    );

    obj.insert("params".to_string(), theme.to_json_value());

    Value::Object(obj)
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

/// Parses and validates a JSON-RPC 2.0 bridge message posted by the HTML render bootstrap script.
pub fn parse_html_bridge_message(data: &Value) -> Option<HtmlBridgeMessage> {
    let obj = data.as_object()?;

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return None;
    }

    let method = obj.get("method").and_then(Value::as_str)?;
    let params = obj.get("params").and_then(Value::as_object)?;

    match method {
        SIZE_CHANGED_METHOD | LEGACY_SIZE_CHANGED_METHOD => {
            let height = params.get("height").and_then(Value::as_f64)?;

            (height.is_finite() && height > 0.0)
                .then_some(HtmlBridgeMessage::SizeChanged { height })
        }
        OPEN_LINK_METHOD | LEGACY_OPEN_LINK_METHOD => {
            let raw_url = params.get("url").and_then(Value::as_str)?.trim();

            if raw_url.is_empty()
                || raw_url.len() > MAX_LINK_URL_LENGTH
                || raw_url
                    .bytes()
                    .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            {
                return None;
            }

            if !(starts_with_ignore_ascii_case(raw_url, "http://")
                || starts_with_ignore_ascii_case(raw_url, "https://"))
            {
                return None;
            }

            let after_scheme = raw_url.split_once("://")?.1;

            if after_scheme.is_empty() || after_scheme.starts_with('/') {
                return None;
            }

            Some(HtmlBridgeMessage::OpenLink {
                url: raw_url.to_string(),
            })
        }
        OPEN_IMAGE_METHOD | LEGACY_OPEN_IMAGE_METHOD => {
            let clicked = normalize_safe_raster_image(
                params.get("src").and_then(Value::as_str),
                params.get("name").and_then(Value::as_str),
            )?;

            let mut gallery = Vec::new();
            let mut active_index: Option<usize> = None;

            let requested_index = params
                .get("index")
                .and_then(Value::as_i64)
                .and_then(|v| usize::try_from(v).ok());

            if let Some(entries) = params.get("images").and_then(Value::as_array) {
                for (i, entry) in entries.iter().take(MAX_GALLERY_IMAGES).enumerate() {
                    let Some(entry_obj) = entry.as_object() else {
                        continue;
                    };

                    let Some(normalized) = normalize_safe_raster_image(
                        entry_obj.get("src").and_then(Value::as_str),
                        entry_obj.get("name").and_then(Value::as_str),
                    ) else {
                        continue;
                    };

                    if requested_index == Some(i) {
                        active_index = Some(gallery.len());
                    }

                    gallery.push(normalized);
                }
            }

            if let Some(idx) = active_index
                && gallery.get(idx).is_some_and(|item| item.src == clicked.src)
            {
                Some(HtmlBridgeMessage::OpenImage {
                    images: gallery,
                    index: idx,
                })
            } else {
                Some(HtmlBridgeMessage::OpenImage {
                    images: vec![clicked],
                    index: 0,
                })
            }
        }
        _ => None,
    }
}

fn normalize_safe_raster_image(
    src: Option<&str>,
    name: Option<&str>,
) -> Option<HtmlBridgeImageItem> {
    let src = src?;

    if !is_safe_raster_data_url(src) {
        return None;
    }

    let label = name
        .map(|raw| truncate_chars_plain(raw.trim(), HTML_RENDER_MAX_TITLE_LENGTH))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Image".to_string());

    Some(HtmlBridgeImageItem {
        src: src.to_string(),
        name: label,
    })
}

fn is_safe_raster_data_url(src: &str) -> bool {
    let rest = if let Some(r) = strip_ascii_prefix(src, "data:image/png;base64,") {
        r
    } else if let Some(r) = strip_ascii_prefix(src, "data:image/jpeg;base64,") {
        r
    } else if let Some(r) = strip_ascii_prefix(src, "data:image/webp;base64,") {
        r
    } else if let Some(r) = strip_ascii_prefix(src, "data:image/gif;base64,") {
        r
    } else {
        return false;
    };

    !rest.is_empty()
        && rest.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'+' | b'/' | b'=' | b' ' | b'\t' | b'\r' | b'\n')
        })
}

/// Detects viewport-height CSS units (`vh`, `svh`, `lvh`, `dvh`, `vb`, `svb`, `lvb`, `dvb`,
/// `vmax`, `svmax`, `lvmax`, `dvmax`) in stylesheets, inline `style` attributes, or scripts so
/// auto-sized inline frames cannot enter infinite growth loops.
pub fn find_viewport_height_unit(html: &str) -> Option<String> {
    let bytes = html.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        let Some(rel) = memchr_lt(&bytes[i..]) else {
            break;
        };

        let tag_start = i + rel;

        if bytes[tag_start..].starts_with(b"<!--") {
            if let Some(end_rel) = find_bytes(&bytes[tag_start + 4..], b"-->") {
                i = tag_start + 4 + end_rel + 3;
            } else {
                break;
            }

            continue;
        }

        let Some((tag_name_start, tag_name_end, tag_close)) = scan_opening_tag(bytes, tag_start)
        else {
            i = tag_start + 1;

            continue;
        };

        let tag_name = &html[tag_name_start..tag_name_end];
        let attrs = &html[tag_name_end..tag_close];

        let after_tag = if tag_close < bytes.len() {
            tag_close + 1
        } else {
            bytes.len()
        };

        if let Some(found) = find_viewport_unit_in_tag_style_attr(attrs) {
            return Some(found);
        }

        if tag_name.eq_ignore_ascii_case("style") {
            let content_end = find_closing_tag(bytes, after_tag, "style").unwrap_or(bytes.len());

            if let Some(found) = find_viewport_unit_in_css(&html[after_tag..content_end]) {
                return Some(found);
            }

            i = skip_past_tag_close(bytes, content_end);

            continue;
        }

        if tag_name.eq_ignore_ascii_case("script") {
            let content_end = find_closing_tag(bytes, after_tag, "script").unwrap_or(bytes.len());

            if let Some(found) = find_viewport_unit_in_script(&html[after_tag..content_end]) {
                return Some(found);
            }

            i = skip_past_tag_close(bytes, content_end);

            continue;
        }

        i = after_tag;
    }

    None
}

fn find_viewport_unit_in_tag_style_attr(attrs: &str) -> Option<String> {
    let bytes = attrs.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        if i >= bytes.len() || bytes[i] == b'/' {
            break;
        }

        let name_start = i;

        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }

        let name = &attrs[name_start..i];

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;

            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }

            if i >= bytes.len() {
                break;
            }

            let val_slice = if matches!(bytes[i], b'"' | b'\'') {
                let quote = bytes[i];
                let start = i + 1;

                i = start;

                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }

                let val = &attrs[start..i];

                if i < bytes.len() {
                    i += 1;
                }

                val
            } else {
                let start = i;

                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }

                &attrs[start..i]
            };

            if name.eq_ignore_ascii_case("style")
                && let Some(found) = find_viewport_unit_in_css(val_slice)
            {
                return Some(found);
            }
        }
    }

    None
}

fn find_viewport_unit_in_script(script: &str) -> Option<String> {
    let bytes = script.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        if bytes[i..].starts_with(b"<!--") {
            if let Some(end_rel) = find_bytes(&bytes[i + 4..], b"-->") {
                i += 4 + end_rel + 3;
            } else {
                break;
            }

            continue;
        }

        if bytes[i] == b'<'
            && let Some((name_start, name_end, tag_close)) = scan_opening_tag(bytes, i)
            && script[name_start..name_end].eq_ignore_ascii_case("style")
        {
            let after_tag = if tag_close < bytes.len() {
                tag_close + 1
            } else {
                bytes.len()
            };

            let content_end = find_closing_tag(bytes, after_tag, "style").unwrap_or(bytes.len());

            if let Some(found) = find_viewport_unit_in_css(&script[after_tag..content_end]) {
                return Some(found);
            }

            i = skip_past_tag_close(bytes, content_end);

            continue;
        }

        if bytes[i].is_ascii_whitespace()
            && i + 6 < bytes.len()
            && script[i + 1..].len() >= 5
            && starts_with_ignore_ascii_case(&script[i + 1..], "style")
        {
            let mut j = i + 6;

            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }

            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;

                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }

                if j < bytes.len() {
                    let (val, next_i) = if matches!(bytes[j], b'"' | b'\'') {
                        let quote = bytes[j];
                        let start = j + 1;

                        let mut end = start;

                        while end < bytes.len() && bytes[end] != quote {
                            end += 1;
                        }

                        (&script[start..end], (end + 1).min(bytes.len()))
                    } else {
                        let start = j;

                        let mut end = start;

                        while end < bytes.len()
                            && !bytes[end].is_ascii_whitespace()
                            && bytes[end] != b'>'
                        {
                            end += 1;
                        }

                        (&script[start..end], end)
                    };

                    if let Some(found) = find_viewport_unit_in_css(val) {
                        return Some(found);
                    }

                    i = next_i;

                    continue;
                }
            }
        }

        i += 1;
    }

    None
}

fn find_viewport_unit_in_css(css: &str) -> Option<String> {
    let bytes = css.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];

        // Skip CSS escapes.
        if b == b'\\' {
            i = (i + 2).min(bytes.len());

            continue;
        }

        // Skip /* ... */ comments.
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            if let Some(end_rel) = find_bytes(&bytes[i + 2..], b"*/") {
                i += 2 + end_rel + 2;
            } else {
                break;
            }

            continue;
        }

        // Skip quoted CSS strings.
        if matches!(b, b'"' | b'\'') {
            let quote = b;

            i += 1;

            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());

                    continue;
                }

                if bytes[i] == quote {
                    i += 1;

                    break;
                }

                if matches!(bytes[i], b'\r' | b'\n' | 0x0c) {
                    break;
                }

                i += 1;
            }

            continue;
        }

        // Skip unquoted url(...) payloads (e.g. inline data: URIs).
        if (b == b'u' || b == b'U')
            && starts_with_ignore_ascii_case(&css[i..], "url(")
            && !is_css_ident_prev(bytes, i)
        {
            let mut j = i + 4;

            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }

            if !matches!(bytes.get(j), Some(b'"' | b'\'')) {
                while j < bytes.len() && bytes[j] != b')' {
                    j += 1;
                }

                i = (j + 1).min(bytes.len());

                continue;
            }
        }

        if let Some((token_end, matched)) = match_viewport_height_token(css, i) {
            let _ = token_end;

            return Some(matched.to_string());
        }

        i += 1;
    }

    None
}

fn is_css_ident_prev(bytes: &[u8], idx: usize) -> bool {
    idx > 0
        && matches!(
            bytes[idx - 1],
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-'
        )
}

fn match_viewport_height_token(text: &str, start: usize) -> Option<(usize, &str)> {
    let bytes = text.as_bytes();

    // Negative lookbehind equivalent: (?<![\w.+/\\-])
    if start > 0 {
        let prev = bytes[start - 1];

        if prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'.' | b'+' | b'/' | b'\\' | b'-')
        {
            return None;
        }
    }

    let mut i = start;

    if matches!(bytes.get(i), Some(b'+' | b'-')) {
        i += 1;
    }

    let digits_before = i;

    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }

    let has_int = i > digits_before;

    let mut has_frac = false;

    if bytes.get(i) == Some(&b'.') {
        let frac_start = i + 1;

        let mut frac_end = frac_start;

        while frac_end < bytes.len() && bytes[frac_end].is_ascii_digit() {
            frac_end += 1;
        }

        if frac_end > frac_start {
            has_frac = true;
            i = frac_end;
        } else if !has_int {
            return None;
        }
    }

    if !has_int && !has_frac {
        return None;
    }

    // Optional scientific notation exponent (e.g., 1e2vh).
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut exp_i = i + 1;

        if matches!(bytes.get(exp_i), Some(b'+' | b'-')) {
            exp_i += 1;
        }

        let exp_digits = exp_i;

        while exp_i < bytes.len() && bytes[exp_i].is_ascii_digit() {
            exp_i += 1;
        }

        if exp_i > exp_digits {
            i = exp_i;
        }
    }

    // Match [sld]?v(h|b|max) case-insensitively.
    let unit_start = i;

    if matches!(
        bytes.get(i).map(u8::to_ascii_lowercase),
        Some(b's' | b'l' | b'd')
    ) && bytes.get(i + 1).map(u8::to_ascii_lowercase) == Some(b'v')
    {
        i += 1;
    }

    if bytes.get(i).map(u8::to_ascii_lowercase) != Some(b'v') {
        return None;
    }

    i += 1;

    if matches!(bytes.get(i).map(u8::to_ascii_lowercase), Some(b'h' | b'b')) {
        i += 1;
    } else if i + 3 <= bytes.len() && text[i..i + 3].eq_ignore_ascii_case("max") {
        i += 3;
    } else {
        return None;
    }

    // Negative lookahead equivalent: (?![\w-])
    if let Some(&next) = bytes.get(i)
        && (next.is_ascii_alphanumeric() || matches!(next, b'_' | b'-'))
    {
        return None;
    }

    let _ = unit_start;

    Some((i, &text[start..i]))
}

/// Injects theme CSS variables and the host communication bootstrap at the start of `<head>`
/// so initial paint matches the viewer's color scheme before any author scripts run.
///
/// Idempotent: returns `html` unchanged when the bootstrap `<style id="nmd-theme">` (or legacy
/// `nmt-theme`) marker is already present.
pub fn inject_html_render_bootstrap(html: &str) -> String {
    if has_bootstrap_style_tag(html) {
        return html.to_string();
    }

    let scan = blank_non_markup(html);
    let markup = build_bootstrap_markup(&scan);

    if let Some((_, _, head_close)) = find_opening_tag_named(&scan, "head") {
        let at = (head_close + 1).min(html.len());

        let mut out = String::with_capacity(html.len() + markup.len());

        out.push_str(&html[..at]);
        out.push_str(&markup);
        out.push_str(&html[at..]);

        return out;
    }

    if let Some((_, _, html_close)) = find_opening_tag_named(&scan, "html") {
        let at = (html_close + 1).min(html.len());

        let mut out = String::with_capacity(html.len() + markup.len() + 13);

        out.push_str(&html[..at]);
        out.push_str("<head>");
        out.push_str(&markup);
        out.push_str("</head>");
        out.push_str(&html[at..]);

        return out;
    }

    if let Some(doctype_end) = find_leading_doctype_end(html) {
        let mut out = String::with_capacity(html.len() + markup.len() + 13);

        out.push_str(&html[..doctype_end]);
        out.push_str("<head>");
        out.push_str(&markup);
        out.push_str("</head>");
        out.push_str(&html[doctype_end..]);

        return out;
    }

    let mut out = String::with_capacity(html.len() + markup.len() + 28);

    out.push_str("<!doctype html><head>");
    out.push_str(&markup);
    out.push_str("</head>");
    out.push_str(html);

    out
}

fn has_bootstrap_style_tag(html: &str) -> bool {
    let bytes = html.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        let Some(rel) = memchr_lt(&bytes[i..]) else {
            break;
        };

        let pos = i + rel;

        if bytes[pos..].starts_with(b"<!--") {
            if let Some(end_rel) = find_bytes(&bytes[pos + 4..], b"-->") {
                i = pos + 4 + end_rel + 3;
            } else {
                break;
            }

            continue;
        }

        if let Some((name_start, name_end, tag_close)) = scan_opening_tag(bytes, pos) {
            let name = &html[name_start..name_end];
            let after_tag = (tag_close + 1).min(bytes.len());

            if name.eq_ignore_ascii_case("style") {
                let attrs = &html[name_end..tag_close];

                if has_attr_value(attrs, "id", "nmd-theme")
                    || has_attr_value(attrs, "id", "nmt-theme")
                {
                    return true;
                }

                let content_end =
                    find_closing_tag(bytes, after_tag, "style").unwrap_or(bytes.len());

                i = skip_past_tag_close(bytes, content_end);

                continue;
            }

            if name.eq_ignore_ascii_case("plaintext") {
                break;
            }

            if is_raw_text_tag(name) {
                let content_end = find_closing_tag(bytes, after_tag, name).unwrap_or(bytes.len());

                i = skip_past_tag_close(bytes, content_end);

                continue;
            }

            if name.eq_ignore_ascii_case("template") {
                i = find_matching_template_end(bytes, after_tag);

                continue;
            }

            i = after_tag;
        } else {
            i = pos + 1;
        }
    }

    false
}

fn build_bootstrap_markup(scan: &str) -> String {
    let default_css = format!(
        "{}@media (prefers-color-scheme: dark){{{}}}{BASE_CSS}",
        format_root_rule(HtmlRenderAppearance::Light, DEFAULT_LIGHT_VARIABLES),
        format_root_rule(HtmlRenderAppearance::Dark, DEFAULT_DARK_VARIABLES),
    );

    let head_prefix_end = scan.floor_char_boundary(4096);
    let needs_charset = !has_meta_charset(&scan[..head_prefix_end]);
    let needs_viewport = !has_viewport_meta(scan);

    let base_css_json = serde_json::to_string(BASE_CSS).unwrap_or_else(|_| "\"\"".to_string());

    let script = format!(
        concat!(
            "(function(){{'use strict';",
            "var s=document.getElementById('nmd-theme')||document.getElementById('nmt-theme');if(!s)return;",
            "var b={base_css_json};",
            "var P=/[#&](?:{contain_scroll}|nmt-contain-scroll)(?:&|$)/.test(location.hash);",
            "function postHost(msg){{try{{",
            "if(window.webkit&&window.webkit.messageHandlers&&window.webkit.messageHandlers.nmdHtml){{window.webkit.messageHandlers.nmdHtml.postMessage(JSON.stringify(msg));return;}}",
            "if(window.chrome&&window.chrome.webview&&typeof window.chrome.webview.postMessage==='function'){{window.chrome.webview.postMessage(JSON.stringify(msg));return;}}",
            "if(window.parent&&window.parent!==window){{window.parent.postMessage(msg,'*');}}",
            "}}catch(_){{}}}}",
            "function applyTheme(t){{if(!t||typeof t!=='object'||!t.variables||typeof t.variables!=='object')return;",
            "var scheme=t.appearance==='light'?'light':'dark';",
            "var css=':root{{color-scheme:'+scheme+';';",
            "for(var k in t.variables){{if(/^--[a-z0-9-]+$/.test(k))css+=k+':'+String(t.variables[k]).replace(/[;{{}}<>\\\\]/g,'')+';';}}",
            "s.textContent=css+'}}'+b;document.documentElement.classList.toggle('dark',scheme==='dark');}}",
            "window.__nmdApplyTheme=applyTheme;",
            "try{{var m=/[#&](?:{theme_key}|{legacy_theme_key})=([^&]*)/.exec(location.hash);if(m)applyTheme(JSON.parse(decodeURIComponent(m[1])));}}catch(_){{}}",
            "try{{window.open=function(){{return null;}};}}catch(_){{}}",
            "if(window.navigation&&typeof window.navigation.addEventListener==='function'){{window.navigation.addEventListener('navigate',function(e){{if(!e.hashChange&&e.cancelable)e.preventDefault();}});}}",
            "window.addEventListener('message',function(e){{var d=e.data;if(!d||d.jsonrpc!=='2.0'||(d.method!=={theme_method}&&d.method!=={legacy_theme_method}))return;applyTheme(d.params);}});",
            "document.addEventListener('submit',function(e){{e.preventDefault();}},true);",
            "document.addEventListener('click',function(e){{",
            "var path=e.composedPath?e.composedPath():[e.target];var anchor=null;",
            "for(var i=0;i<path.length;i++){{var n=path[i];if(n&&n.matches&&n.matches('a[href]')){{anchor=n;break;}}}}",
            "if(!anchor)return;var href=anchor.getAttribute('href')||'';if(href.charAt(0)==='#')return;",
            "e.preventDefault();if(!e.isTrusted)return;var u;try{{u=new URL(href,document.baseURI);}}catch(_){{return;}}",
            "if(u.protocol==='http:'||u.protocol==='https:'){{postHost({{jsonrpc:'2.0',method:{open_link},params:{{url:u.href}}}});}}",
            "}},true);",
            "if(P){{{scroll_into_view}}}",
            "var reported=-1,pending=false;",
            "function measure(){{pending=false;var root=document.documentElement;var h=root.getBoundingClientRect().height;",
            "var body=document.body;if(body&&body.scrollHeight>body.clientHeight)h+=body.scrollHeight-body.clientHeight;",
            "h=Math.ceil(h);if(h>0&&h!==reported){{reported=h;postHost({{jsonrpc:'2.0',method:{size_method},params:{{height:h}}}});}}}}",
            "function schedule(){{if(pending)return;pending=true;if(typeof requestAnimationFrame==='function')requestAnimationFrame(measure);else setTimeout(measure,16);}}",
            "if(typeof ResizeObserver==='function'){{var ro=new ResizeObserver(schedule);ro.observe(document.documentElement);document.addEventListener('DOMContentLoaded',function(){{if(document.body)ro.observe(document.body);}});}}",
            "if(typeof MutationObserver==='function'){{document.addEventListener('DOMContentLoaded',function(){{if(document.body)new MutationObserver(schedule).observe(document.body,{{childList:true,subtree:true,characterData:true,attributes:true}});}});}}",
            "document.addEventListener('DOMContentLoaded',schedule);window.addEventListener('load',schedule);",
            "if(document.fonts&&document.fonts.ready)document.fonts.ready.then(schedule);",
            "window.addEventListener('click',function(e){{",
            "var t=e.composedPath?e.composedPath()[0]:e.target;",
            "if(!e.isTrusted||e.defaultPrevented||e.button!==0||e.metaKey||e.ctrlKey||e.shiftKey||e.altKey||!t||t.tagName!=='IMG'||(t.closest&&t.closest('a[href],button')))return;",
            "var u=t.currentSrc||t.src;if(!u)return;",
            "setTimeout(function(){{if(e.defaultPrevented)return;var g=[],idx=-1;",
            "Array.prototype.forEach.call(document.images,function(img){{var v=img.currentSrc||img.src;if(!v||(img.closest&&img.closest('a[href],button')))return;if(img===t)idx=g.length;g.push({{src:v,name:img.alt||img.title||''}});}});",
            "postHost({{jsonrpc:'2.0',method:{open_image},params:{{src:u,name:t.alt||t.title||'',images:g,index:idx}}}});}});",
            "}});}})();"
        ),
        base_css_json = base_css_json,
        contain_scroll = CONTAIN_SCROLL_FRAGMENT_KEY,
        theme_key = THEME_FRAGMENT_KEY,
        legacy_theme_key = LEGACY_THEME_FRAGMENT_KEY,
        theme_method = serde_json::to_string(THEME_UPDATE_METHOD).unwrap(),
        legacy_theme_method = serde_json::to_string(LEGACY_THEME_UPDATE_METHOD).unwrap(),
        open_link = serde_json::to_string(OPEN_LINK_METHOD).unwrap(),
        size_method = serde_json::to_string(SIZE_CHANGED_METHOD).unwrap(),
        open_image = serde_json::to_string(OPEN_IMAGE_METHOD).unwrap(),
        scroll_into_view = CONTAINED_SCROLL_INTO_VIEW,
    );

    let mut out = String::with_capacity(default_css.len() + script.len() + 160);

    if needs_charset {
        out.push_str(r#"<meta charset="utf-8">"#);
    }

    if needs_viewport {
        out.push_str(r#"<meta name="viewport" content="width=device-width, initial-scale=1">"#);
    }

    out.push_str(r#"<style id="nmd-theme">"#);
    out.push_str(&default_css);
    out.push_str("</style><script>");
    out.push_str(&script);
    out.push_str("</script>");

    out
}

fn format_root_rule(appearance: HtmlRenderAppearance, vars: &[(&str, &str)]) -> String {
    let mut out = format!(":root{{color-scheme:{};", appearance.as_str());

    for &(key, value) in vars {
        if is_valid_css_var_name(key) {
            let clean = sanitize_css_var_value(value);

            if !clean.is_empty() {
                let _ = write!(out, "{key}:{clean};");
            }
        }
    }

    out.push('}');

    out
}

fn is_valid_css_var_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("--") else {
        return false;
    };

    !rest.is_empty()
        && rest
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn sanitize_css_var_value(value: &str) -> String {
    value
        .chars()
        .filter(|&c| !matches!(c, ';' | '{' | '}' | '<' | '>' | '\\'))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Replaces comments, raw-text elements (`script`, `style`, `textarea`, `title`, `xmp`, `iframe`,
/// `noembed`, `noframes`, `noscript`, `plaintext`), and nested `<template>` blocks with equal-byte
/// ASCII spaces so byte offsets into the original HTML remain exact.
fn blank_non_markup(html: &str) -> String {
    let bytes = html.as_bytes();

    let mut out = bytes.to_vec();
    let mut i = 0;

    while i < bytes.len() {
        let Some(rel) = memchr_lt(&bytes[i..]) else {
            break;
        };

        let start = i + rel;

        if bytes[start..].starts_with(b"<!--") {
            let end = find_bytes(&bytes[start + 4..], b"-->")
                .map(|r| start + 4 + r + 3)
                .unwrap_or(bytes.len());

            out[start..end].fill(b' ');

            i = end;

            continue;
        }

        if let Some((name_start, name_end, tag_close)) = scan_opening_tag(bytes, start) {
            let name = &html[name_start..name_end];

            let after_tag = if tag_close < bytes.len() {
                tag_close + 1
            } else {
                bytes.len()
            };

            if name.eq_ignore_ascii_case("plaintext") {
                out[start..].fill(b' ');

                break;
            }

            if is_raw_text_tag(name) {
                let end = find_closing_tag(bytes, after_tag, name)
                    .map(|close_start| skip_past_tag_close(bytes, close_start))
                    .unwrap_or(bytes.len());

                out[start..end].fill(b' ');

                i = end;

                continue;
            }

            if name.eq_ignore_ascii_case("template") {
                let end = find_matching_template_end(bytes, after_tag);

                out[start..end].fill(b' ');

                i = end;

                continue;
            }

            i = after_tag;
        } else {
            i = start + 1;
        }
    }

    String::from_utf8(out).unwrap_or_else(|_| html.to_string())
}

fn is_raw_text_tag(name: &str) -> bool {
    name.eq_ignore_ascii_case("script")
        || name.eq_ignore_ascii_case("style")
        || name.eq_ignore_ascii_case("textarea")
        || name.eq_ignore_ascii_case("title")
        || name.eq_ignore_ascii_case("xmp")
        || name.eq_ignore_ascii_case("iframe")
        || name.eq_ignore_ascii_case("noembed")
        || name.eq_ignore_ascii_case("noframes")
        || name.eq_ignore_ascii_case("noscript")
}

fn find_matching_template_end(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 1usize;

    while i < bytes.len() && depth > 0 {
        let Some(rel) = memchr_lt(&bytes[i..]) else {
            return bytes.len();
        };

        let pos = i + rel;

        if bytes.get(pos + 1) == Some(&b'/') {
            if let Some((name_start, name_end, tag_close)) = scan_closing_tag(bytes, pos)
                && bytes[name_start..name_end].eq_ignore_ascii_case(b"template")
            {
                depth -= 1;
                i = (tag_close + 1).min(bytes.len());

                continue;
            }
        } else if let Some((name_start, name_end, tag_close)) = scan_opening_tag(bytes, pos)
            && bytes[name_start..name_end].eq_ignore_ascii_case(b"template")
        {
            depth += 1;
            i = (tag_close + 1).min(bytes.len());

            continue;
        }

        i = pos + 1;
    }

    i
}

fn find_opening_tag_named(scan: &str, target: &str) -> Option<(usize, usize, usize)> {
    let bytes = scan.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        let rel = memchr_lt(&bytes[i..])?;
        let pos = i + rel;

        if let Some((name_start, name_end, tag_close)) = scan_opening_tag(bytes, pos) {
            if scan[name_start..name_end].eq_ignore_ascii_case(target) {
                return Some((name_start, name_end, tag_close));
            }

            i = (tag_close + 1).min(bytes.len());
        } else {
            i = pos + 1;
        }
    }

    None
}

fn find_leading_doctype_end(html: &str) -> Option<usize> {
    let bytes = html.as_bytes();

    let mut i = 0;

    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }

    if !starts_with_ignore_ascii_case(&html[i..], "<!doctype") {
        return None;
    }

    let gt = bytes[i..].iter().position(|&b| b == b'>')?;

    Some(i + gt + 1)
}

fn has_meta_charset(scan_prefix: &str) -> bool {
    let bytes = scan_prefix.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        let Some(rel) = memchr_lt(&bytes[i..]) else {
            break;
        };

        let pos = i + rel;

        if let Some((name_start, name_end, tag_close)) = scan_opening_tag(bytes, pos) {
            if scan_prefix[name_start..name_end].eq_ignore_ascii_case("meta")
                && scan_prefix[name_end..tag_close]
                    .to_ascii_lowercase()
                    .contains("charset")
            {
                return true;
            }

            i = (tag_close + 1).min(bytes.len());
        } else {
            i = pos + 1;
        }
    }

    false
}

fn has_viewport_meta(scan: &str) -> bool {
    let bytes = scan.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        let Some(rel) = memchr_lt(&bytes[i..]) else {
            break;
        };

        let pos = i + rel;

        if let Some((name_start, name_end, tag_close)) = scan_opening_tag(bytes, pos) {
            if scan[name_start..name_end].eq_ignore_ascii_case("meta")
                && has_attr_value(&scan[name_end..tag_close], "name", "viewport")
            {
                return true;
            }

            i = (tag_close + 1).min(bytes.len());
        } else {
            i = pos + 1;
        }
    }

    false
}

fn has_attr_value(attrs: &str, target_name: &str, target_value: &str) -> bool {
    let bytes = attrs.as_bytes();

    let mut i = 0;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        if i >= bytes.len() || bytes[i] == b'/' {
            break;
        }

        let name_start = i;

        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }

        let name = &attrs[name_start..i];

        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }

        let mut value = "";

        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;

            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }

            if i < bytes.len() {
                if matches!(bytes[i], b'"' | b'\'') {
                    let quote = bytes[i];
                    let start = i + 1;

                    i = start;

                    while i < bytes.len() && bytes[i] != quote {
                        i += 1;
                    }

                    value = &attrs[start..i];

                    if i < bytes.len() {
                        i += 1;
                    }
                } else {
                    let start = i;

                    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }

                    value = &attrs[start..i];
                }
            }
        }

        if name.eq_ignore_ascii_case(target_name) {
            return value.eq_ignore_ascii_case(target_value);
        }
    }

    false
}

/// Scans `<tagName ...>` starting at `tag_start` (which must point to `<`).
/// Returns `(name_start, name_end, closing_gt_index)` where `closing_gt_index` is the byte index
/// of `>` (or `bytes.len()` if unclosed).
fn scan_opening_tag(bytes: &[u8], tag_start: usize) -> Option<(usize, usize, usize)> {
    if bytes.get(tag_start) != Some(&b'<') {
        return None;
    }

    let name_start = tag_start + 1;

    if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }

    let mut name_end = name_start + 1;

    while name_end < bytes.len()
        && (bytes[name_end].is_ascii_alphanumeric() || matches!(bytes[name_end], b'-' | b':'))
    {
        name_end += 1;
    }

    // Tag name must be followed by whitespace, `/`, `>`, or EOF.
    if let Some(&next) = bytes.get(name_end)
        && !next.is_ascii_whitespace()
        && !matches!(next, b'/' | b'>')
    {
        return None;
    }

    let mut i = name_end;

    while i < bytes.len() {
        match bytes[i] {
            b'>' => return Some((name_start, name_end, i)),
            b'"' | b'\'' => {
                let quote = bytes[i];

                i += 1;

                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }

                if i < bytes.len() {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }

    Some((name_start, name_end, bytes.len()))
}

fn scan_closing_tag(bytes: &[u8], tag_start: usize) -> Option<(usize, usize, usize)> {
    if bytes.get(tag_start) != Some(&b'<') || bytes.get(tag_start + 1) != Some(&b'/') {
        return None;
    }

    let name_start = tag_start + 2;

    if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }

    let mut name_end = name_start + 1;

    while name_end < bytes.len()
        && (bytes[name_end].is_ascii_alphanumeric() || matches!(bytes[name_end], b'-' | b':'))
    {
        name_end += 1;
    }

    let mut i = name_end;

    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }

    if bytes.get(i) == Some(&b'>') {
        Some((name_start, name_end, i))
    } else {
        None
    }
}

fn find_closing_tag(bytes: &[u8], mut i: usize, target: &str) -> Option<usize> {
    let target_bytes = target.as_bytes();

    while i < bytes.len() {
        let rel = memchr_lt(&bytes[i..])?;
        let pos = i + rel;

        if bytes.get(pos + 1) == Some(&b'/')
            && let Some((name_start, name_end, _)) = scan_closing_tag(bytes, pos)
            && bytes[name_start..name_end].eq_ignore_ascii_case(target_bytes)
        {
            return Some(pos);
        }

        i = pos + 1;
    }

    None
}

fn skip_past_tag_close(bytes: &[u8], pos: usize) -> usize {
    if pos >= bytes.len() {
        return bytes.len();
    }

    bytes[pos..]
        .iter()
        .position(|&b| b == b'>')
        .map_or(bytes.len(), |rel| pos + rel + 1)
}

fn memchr_lt(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|&b| b == b'<')
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn percent_encode_uri_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    let mut out = String::with_capacity(input.len() + input.len() / 3);

    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }

    out
}

fn escape_json_for_inline_js(json: &str) -> String {
    json.replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

const GOVERNOR_WINDOW_MS: u64 = 1_000;
const GOVERNOR_MAX_CHANGES_PER_WINDOW: u32 = 20;
const GOVERNOR_RUNAWAY_STEP_PX: u32 = 64;
const GOVERNOR_RUNAWAY_TOLERANCE_PX: u32 = 1;
const GOVERNOR_RUNAWAY_GAP_MS: u64 = 500;
const GOVERNOR_RUNAWAY_STREAK: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HtmlRenderHeightDecision {
    Apply(u32),
    Defer { retry_in_ms: u64 },
    Ignore,
}

/// Rate-limits HTML frame height updates and freezes repeated small monotonic growth streaks
/// (such as viewport-relative sizing loops) while still allowing shrinkage.
#[derive(Clone, Debug, Default)]
pub struct HtmlRenderHeightGovernor {
    applied: Option<u32>,
    window_start_ms: u64,
    changes_in_window: u32,
    last_growth_ms: Option<u64>,
    last_step: u32,
    streak: u32,
    growth_frozen: bool,
}

impl HtmlRenderHeightGovernor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn decide(&mut self, reported_height: f64, now_ms: u64) -> HtmlRenderHeightDecision {
        let height = clamp_html_render_height_f64(reported_height);

        if self.applied == Some(height) {
            return HtmlRenderHeightDecision::Ignore;
        }

        let grows = self.applied.is_some_and(|prev| height > prev);

        if grows && self.growth_frozen {
            return HtmlRenderHeightDecision::Ignore;
        }

        if now_ms.saturating_sub(self.window_start_ms) >= GOVERNOR_WINDOW_MS {
            self.window_start_ms = now_ms;
            self.changes_in_window = 0;
        }

        if self.changes_in_window >= GOVERNOR_MAX_CHANGES_PER_WINDOW {
            let retry_in_ms = self
                .window_start_ms
                .saturating_add(GOVERNOR_WINDOW_MS)
                .saturating_sub(now_ms)
                .max(16);

            return HtmlRenderHeightDecision::Defer { retry_in_ms };
        }

        if let Some(prev) = self.applied
            && height > prev
        {
            let step = height - prev;

            let same_small_step = step <= GOVERNOR_RUNAWAY_STEP_PX
                && step.abs_diff(self.last_step) <= GOVERNOR_RUNAWAY_TOLERANCE_PX;

            let within_gap = self
                .last_growth_ms
                .is_some_and(|last| now_ms.saturating_sub(last) < GOVERNOR_RUNAWAY_GAP_MS);

            self.streak = if same_small_step && within_gap {
                self.streak + 1
            } else {
                0
            };

            self.last_growth_ms = Some(now_ms);
            self.last_step = step;

            if self.streak >= GOVERNOR_RUNAWAY_STREAK {
                self.growth_frozen = true;

                return HtmlRenderHeightDecision::Ignore;
            }
        } else {
            self.streak = 0;
        }

        self.changes_in_window += 1;
        self.applied = Some(height);

        HtmlRenderHeightDecision::Apply(height)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SAMPLE_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn parses_valid_and_rejects_malformed_render_urls() {
        let ok = parse_html_render_request_url(&format!("nmd-html://render/{SAMPLE_ID}"))
            .expect("valid url");

        assert_eq!(ok.as_str(), SAMPLE_ID);

        let with_frag = parse_html_render_request_url(&format!(
            "nmd-html://render/{SAMPLE_ID}#nmd-theme=%7B%7D"
        ))
        .expect("url with fragment");

        assert_eq!(with_frag.as_str(), SAMPLE_ID);

        assert_eq!(
            parse_html_render_request_url("https://example.com/foo"),
            Err(HtmlRenderRequestError::BadUrl)
        );
        assert_eq!(
            parse_html_render_request_url(&format!("nmd-html://evil/{SAMPLE_ID}")),
            Err(HtmlRenderRequestError::UnknownHost)
        );
        assert_eq!(
            parse_html_render_request_url("nmd-html://render/not-a-sha256"),
            Err(HtmlRenderRequestError::InvalidRenderId)
        );
        assert_eq!(
            parse_html_render_request_url(&format!("nmd-html://render/{SAMPLE_ID}/extra")),
            Err(HtmlRenderRequestError::InvalidRenderId)
        );
    }

    #[test]
    fn navigation_guard_allows_only_initial_load_and_same_doc_hashes() {
        let id = HtmlRenderId::from(SAMPLE_ID);
        let base_url = html_render_url(SAMPLE_ID);

        assert!(is_allowed_html_frame_navigation(&id, &base_url, true));
        assert!(!is_allowed_html_frame_navigation(&id, &base_url, false));
        assert!(is_allowed_html_frame_navigation(
            &id,
            &format!("{base_url}#section-2"),
            false
        ));
        assert!(!is_allowed_html_frame_navigation(
            &id,
            "https://example.com",
            true
        ));
        assert!(!is_allowed_html_frame_navigation(
            &id,
            "nmd-html://render/ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff#top",
            false
        ));
    }

    #[test]
    fn detects_viewport_height_units_without_false_positives() {
        assert_eq!(
            find_viewport_height_unit("<style>body { min-height: 100vh; }</style>").as_deref(),
            Some("100vh")
        );
        assert_eq!(
            find_viewport_height_unit(r#"<div style="height: 50dvh">hi</div>"#).as_deref(),
            Some("50dvh")
        );
        assert_eq!(
            find_viewport_height_unit("<style>.box{height:12.5svh}</style>").as_deref(),
            Some("12.5svh")
        );
        assert_eq!(
            find_viewport_height_unit("<style>.box{height:100vmax}</style>").as_deref(),
            Some("100vmax")
        );
        assert_eq!(
            find_viewport_height_unit(
                r#"<script>el.innerHTML = '<style>.a{height:80lvh}</style>'</script>"#
            )
            .as_deref(),
            Some("80lvh")
        );

        // Allowed cases must not false-positive.
        assert_eq!(
            find_viewport_height_unit("<style>.box{width:100vw;height:360px}</style>"),
            None
        );
        assert_eq!(
            find_viewport_height_unit("<p>Avoid 100vh in body prose</p>"),
            None
        );
        assert_eq!(
            find_viewport_height_unit("<!-- <style>body{height:100vh}</style> --><div>ok</div>"),
            None
        );
        assert_eq!(
            find_viewport_height_unit(
                r#"<style>/* 100vh */ .a { content: "100vh"; background: url(data:image/png;base64,100vh); }</style>"#
            ),
            None
        );
        assert_eq!(
            find_viewport_height_unit("<style>.h-100vh { height: 240px; }</style>"),
            None
        );
    }

    #[test]
    fn injects_bootstrap_into_real_head_skipping_comments_and_templates_idempotently() {
        let html = concat!(
            "<!-- <head>fake</head> -->",
            "<!doctype html><html>",
            "<template><head>nested</head></template>",
            "<head><title>Chart</title></head>",
            "<body><div id='app'>Hi</div></body></html>"
        );

        let injected = inject_html_render_bootstrap(html);

        assert!(injected.contains(r#"<style id="nmd-theme">"#));
        assert!(injected.contains("window.__nmdApplyTheme=applyTheme"));
        assert!(injected.contains("window.webkit.messageHandlers.nmdHtml"));
        assert!(injected.contains("window.chrome.webview.postMessage"));

        // Must be placed right after the real `<head>`, not inside the comment or template.
        let real_head_pos = injected
            .find("<head><meta")
            .expect("injected after real head");

        let template_pos = injected.find("</template>").expect("template end");

        assert!(real_head_pos > template_pos);

        // Idempotent when called a second time.
        assert_eq!(inject_html_render_bootstrap(&injected), injected);
    }

    #[test]
    fn parses_bridge_messages_and_rejects_unsafe_urls_or_images() {
        assert_eq!(
            parse_html_bridge_message(&json!({
                "jsonrpc": "2.0",
                "method": "nmd/html-size",
                "params": { "height": 512 }
            })),
            Some(HtmlBridgeMessage::SizeChanged { height: 512.0 })
        );

        assert_eq!(
            parse_html_bridge_message(&json!({
                "jsonrpc": "2.0",
                "method": "nmd/html-open-link",
                "params": { "url": "https://example.com/docs" }
            })),
            Some(HtmlBridgeMessage::OpenLink {
                url: "https://example.com/docs".to_string()
            })
        );

        assert_eq!(
            parse_html_bridge_message(&json!({
                "jsonrpc": "2.0",
                "method": "nmd/html-open-link",
                "params": { "url": "javascript:alert(1)" }
            })),
            None
        );

        assert_eq!(
            parse_html_bridge_message(&json!({
                "jsonrpc": "2.0",
                "method": "nmd/html-open-link",
                "params": { "url": "file:///etc/passwd" }
            })),
            None
        );

        let png = "data:image/png;base64,iVBORw0KGgo=";

        assert_eq!(
            parse_html_bridge_message(&json!({
                "jsonrpc": "2.0",
                "method": "nmd/html-open-image",
                "params": {
                    "src": png,
                    "name": "Chart",
                    "images": [
                        { "src": "data:image/svg+xml;base64,PHN2Zz4=", "name": "BadSvg" },
                        { "src": png, "name": "Chart" }
                    ],
                    "index": 1
                }
            })),
            Some(HtmlBridgeMessage::OpenImage {
                images: vec![HtmlBridgeImageItem {
                    src: png.to_string(),
                    name: "Chart".to_string(),
                }],
                index: 0,
            })
        );
    }

    #[test]
    fn height_governor_rate_limits_and_freezes_runaway_growth_while_allowing_shrink() {
        let mut gov = HtmlRenderHeightGovernor::new();

        assert_eq!(
            gov.decide(200.0, 1000),
            HtmlRenderHeightDecision::Apply(200)
        );
        assert_eq!(gov.decide(200.0, 1010), HtmlRenderHeightDecision::Ignore);

        // 10 consecutive monotonic 20px growth steps trigger runaway freeze.
        let mut t = 1100;
        let mut h = 220.0;

        for step in 0..10 {
            let decision = gov.decide(h, t);

            assert_eq!(
                decision,
                HtmlRenderHeightDecision::Apply(h as u32),
                "step {step} should apply"
            );

            h += 20.0;
            t += 50;
        }

        // Next growth step is frozen and ignored.
        assert_eq!(gov.decide(h, t), HtmlRenderHeightDecision::Ignore);
        assert_eq!(
            gov.decide(h + 200.0, t + 2000),
            HtmlRenderHeightDecision::Ignore
        );

        // Shrinking is still allowed even when growth is frozen.
        assert_eq!(
            gov.decide(300.0, t + 2100),
            HtmlRenderHeightDecision::Apply(300)
        );
    }
}
