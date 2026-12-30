//! Pure-Rust Mermaid diagram rendering powered by `merman` (`resvg_safe` SVG pipeline) and
//! GPUI's built-in `SvgRenderer` (system fonts, CJK/Emoji fallback, Retina rasterization).
//!
//! All parsing, layout, text measurement, and SVG rasterization execute on GPUI's background
//! executor. Render passes perform strictly read-only cache peeks. Retired `Arc<RenderImage>`
//! handles from LRU eviction or cache clears are dropped via `cx.drop_image(...)`
//! so Metal sprite atlas memory remains bounded.

use std::cell::RefCell;
use std::fmt;
use std::io::Cursor;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    App, EntityId, Image as GpuiImage, ImageFormat as GpuiImageFormat, ParsedSvg, RenderImage,
    Rgba, SharedString, SvgRenderer, SvgTextFont, WeakEntity, Window,
};
use image::{DynamicImage, ImageFormat, RgbaImage};
use merman::svg::{
    HostMeasurementResult, HostTextMeasurement, HostTextMeasurementRequest, HostTextMeasurer,
    MeasurementProfileId, SvgDebugOptions, SvgEnvironment, SvgPipeline, SvgRenderOptions,
    TextMeasurementOperation, TextMeasurementPhase, TextMeasurementPolicy,
    TextMeasurementProfileIdentity, TextMetrics, TextStyle,
};
use merman::{
    MermaidConfig, OperationControl, RenderOutput, RenderRequest, Renderer, SemanticParser,
    SvgRequest,
};
use nmd_platform::capabilities::capabilities;
use nmd_ui::Theme;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde_json::{Map, Value};

#[cfg(test)]
use crate::cache_util::GpuCacheStats;
use crate::cache_util::{
    AssetPeek, BoundedLru, ContentDigest, FNV_OFFSET_BASIS, GpuAssetCacheState, GpuCacheEntry,
    ViewportPinTable, blend_rgba, clear_gpu_cache, composite_rgba,
    dispatch_gpu_asset_batch_with_hook, drop_retired_gpu_images, flush_gpu_drops, fnv_mix,
    mix_hsla, opaque_base, push_unique_pending, record_rendered_mermaid_pin,
    render_image_pixel_size, rgba_bytes, rgba_hex, schedule_svg_font_cache_trim,
    trim_svg_font_cache_background,
};

pub const MAX_MERMAID_SOURCE_BYTES: usize = 64 * 1024;
pub const MAX_MERMAID_CACHE_ENTRIES: usize = 64;
pub const MAX_MERMAID_CACHE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_MERMAID_PARSED_CACHE_ENTRIES: usize = 24;
pub const MAX_QUEUED_MERMAID_JOBS: usize = 32;
pub const MAX_CONCURRENT_MERMAID_JOBS: usize = 2;

const MERMAID_FONT_STACK: &str = capabilities().fonts.mermaid_stack;

/// Returns true when a Markdown fenced code block language identifies a Mermaid diagram.
pub fn is_mermaid_language(language: Option<&SharedString>) -> bool {
    language.is_some_and(|lang| {
        let trimmed = lang.trim();
        trimmed.eq_ignore_ascii_case("mermaid") || trimmed.eq_ignore_ascii_case("mmd")
    })
}

/// Owned snapshot of Onyx theme colors translated for Mermaid rendering on background threads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MermaidThemeSnapshot {
    pub dark_mode: bool,
    pub fingerprint: u64,
    pub background_rgba: [u8; 4],
    pub background: String,
    pub primary_color: String,
    pub primary_text_color: String,
    pub primary_border_color: String,
    pub secondary_color: String,
    pub tertiary_color: String,
    pub line_color: String,
    pub text_color: String,
    pub cluster_bg: String,
    pub cluster_border: String,
    pub note_bg: String,
    pub note_border: String,
    pub accent_color: String,
    pub danger_color: String,
    pub font_family: String,
}

/// Computes an allocation-free fingerprint of all `Theme` fields affecting Mermaid rendering.
fn compute_mermaid_theme_fingerprint(theme: &Theme) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    fnv_mix(&mut hash, &[u8::from(theme.is_dark())]);

    for color in [
        theme.bg_panel,
        theme.fg_primary,
        theme.fg_muted,
        theme.accent,
        theme.bg_control,
        theme.warn_soft,
        theme.warn,
        theme.danger_soft,
    ] {
        mix_hsla(&mut hash, color);
    }

    fnv_mix(&mut hash, theme.ui_font_family.trim().as_bytes());

    hash
}

impl MermaidThemeSnapshot {
    pub fn from_theme(theme: &Theme) -> Self {
        let dark_mode = theme.is_dark();
        let canvas = opaque_base(theme.bg_panel, dark_mode);
        let comp = |color| composite_rgba(Rgba::from(color), canvas);
        let fg_primary = comp(theme.fg_primary);
        let fg_muted = comp(theme.fg_muted);
        let accent = comp(theme.accent);

        let blend_hex = |overlay, dark_ratio, light_ratio| {
            rgba_hex(blend_rgba(
                canvas,
                overlay,
                if dark_mode { dark_ratio } else { light_ratio },
            ))
        };

        let text_hex = rgba_hex(fg_primary);

        Self {
            dark_mode,
            fingerprint: compute_mermaid_theme_fingerprint(theme),
            background_rgba: rgba_bytes(canvas),
            background: rgba_hex(canvas),
            primary_color: rgba_hex(comp(theme.bg_control)),
            primary_text_color: text_hex.clone(),
            primary_border_color: blend_hex(fg_muted, 0.42, 0.34),
            secondary_color: blend_hex(accent, 0.14, 0.08),
            tertiary_color: blend_hex(fg_muted, 0.14, 0.06),
            line_color: rgba_hex(fg_muted),
            text_color: text_hex,
            cluster_bg: blend_hex(fg_primary, 0.04, 0.025),
            cluster_border: blend_hex(fg_muted, 0.30, 0.24),
            note_bg: rgba_hex(comp(theme.warn_soft)),
            note_border: rgba_hex(comp(theme.warn)),
            accent_color: rgba_hex(accent),
            danger_color: rgba_hex(comp(theme.danger_soft)),
            font_family: mermaid_font_stack_for_ui_font(theme.ui_font_family.as_ref()),
        }
    }

    fn to_mermaid_config(&self) -> MermaidConfig {
        let mut vars = Map::new();
        vars.insert("darkMode".into(), Value::Bool(self.dark_mode));
        vars.insert("fontFamily".into(), Value::String(self.font_family.clone()));
        vars.insert("fontSize".into(), Value::String("13px".into()));

        for (key, val) in [
            ("background", &self.background),
            ("mainBkg", &self.primary_color),
            ("primaryColor", &self.primary_color),
            ("primaryTextColor", &self.primary_text_color),
            ("primaryBorderColor", &self.primary_border_color),
            ("secondaryColor", &self.secondary_color),
            ("secondaryTextColor", &self.primary_text_color),
            ("secondaryBorderColor", &self.primary_border_color),
            ("tertiaryColor", &self.tertiary_color),
            ("tertiaryTextColor", &self.primary_text_color),
            ("tertiaryBorderColor", &self.cluster_border),
            ("lineColor", &self.line_color),
            ("textColor", &self.text_color),
            ("nodeBorder", &self.primary_border_color),
            ("clusterBkg", &self.cluster_bg),
            ("clusterBorder", &self.cluster_border),
            ("edgeLabelBackground", &self.background),
            ("noteBkgColor", &self.note_bg),
            ("noteBorderColor", &self.note_border),
            ("noteTextColor", &self.primary_text_color),
            ("actorBkg", &self.primary_color),
            ("actorBorder", &self.primary_border_color),
            ("actorTextColor", &self.primary_text_color),
            ("actorLineColor", &self.line_color),
            ("signalColor", &self.line_color),
            ("signalTextColor", &self.primary_text_color),
            ("labelBoxBkgColor", &self.secondary_color),
            ("labelBoxBorderColor", &self.primary_border_color),
            ("labelTextColor", &self.primary_text_color),
            ("activationBkgColor", &self.secondary_color),
            ("activationBorderColor", &self.accent_color),
            ("cScale0", &self.primary_color),
            ("cScale1", &self.secondary_color),
            ("cScale2", &self.tertiary_color),
            ("errorBkgColor", &self.danger_color),
            ("errorTextColor", &self.primary_text_color),
        ] {
            vars.insert(key.into(), Value::String(val.clone()));
        }

        let mut root = Map::new();
        root.insert("theme".into(), Value::String("base".into()));
        root.insert("darkMode".into(), Value::Bool(self.dark_mode));
        root.insert("fontFamily".into(), Value::String(self.font_family.clone()));
        root.insert("themeVariables".into(), Value::Object(vars));

        MermaidConfig::from_value(Value::Object(root))
    }
}

fn mermaid_font_stack_for_ui_font(ui_font: &str) -> String {
    let trimmed = ui_font.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        return MERMAID_FONT_STACK.to_string();
    }
    let escaped = trimmed.replace('"', "");
    format!(r#""{escaped}", {MERMAID_FONT_STACK}"#)
}

/// Lightweight parsed vector tree retained after off-screen GPU bitmap eviction so scrolling
/// back re-rasterizes in milliseconds without re-running Mermaid layout or font lookup.
#[derive(Clone)]
pub struct ParsedMermaidDiagram {
    pub parsed_svg: Arc<ParsedSvg>,
    pub natural_width: u32,
    pub natural_height: u32,
    pub background_rgba: [u8; 4],
}

/// Cached vector + initial raster output for one Mermaid diagram under one theme.
#[derive(Clone)]
pub struct RenderedMermaidDiagram {
    pub parsed_svg: Arc<ParsedSvg>,
    pub render_image: Arc<RenderImage>,
    pub natural_width: u32,
    pub natural_height: u32,
    pub gpu_bytes: usize,
    pub background_rgba: [u8; 4],
}

impl RenderedMermaidDiagram {
    fn to_parsed(&self) -> ParsedMermaidDiagram {
        ParsedMermaidDiagram {
            parsed_svg: Arc::clone(&self.parsed_svg),
            natural_width: self.natural_width,
            natural_height: self.natural_height,
            background_rgba: self.background_rgba,
        }
    }
}

impl fmt::Debug for RenderedMermaidDiagram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderedMermaidDiagram")
            .field("natural_width", &self.natural_width)
            .field("natural_height", &self.natural_height)
            .field("gpu_bytes", &self.gpu_bytes)
            .finish()
    }
}

#[derive(Clone)]
pub enum MermaidCacheEntry {
    Ready(RenderedMermaidDiagram),
    Failed(SharedString),
}

impl GpuCacheEntry for MermaidCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize {
        match self {
            Self::Ready(diagram) => diagram.gpu_bytes.max(128),
            Self::Failed(_) => 128,
        }
    }

    fn into_render_image(self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready(diagram) => Some(diagram.render_image),
            Self::Failed(_) => None,
        }
    }
}

/// Payload emitted when opening a Mermaid diagram inside the unified Lightbox.
#[derive(Clone, Debug)]
pub struct MermaidLightboxRequest {
    pub source: SharedString,
    pub title: SharedString,
    pub diagram: RenderedMermaidDiagram,
}

pub type MermaidOpenHandler = Rc<dyn Fn(MermaidLightboxRequest, &mut Window, &mut App)>;

/// Diagnostic snapshot of the bounded Mermaid diagram cache.
#[cfg(test)]
pub type MermaidCacheStats = GpuCacheStats;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MermaidCacheKey {
    sip_hash: u64,
    fnv_hash: u64,
    byte_len: usize,
    theme_fingerprint: u64,
}

/// Pending asynchronous Mermaid render job collected during render and dispatched afterward.
#[derive(Clone)]
pub struct MermaidRenderRequest {
    pub key: MermaidCacheKey,
    pub source: SharedString,
    pub theme: MermaidThemeSnapshot,
    pub cached_parsed: Option<ParsedMermaidDiagram>,
}

struct CancelOnDrop(OperationControl);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

type MermaidCacheState = GpuAssetCacheState<MermaidCacheKey, MermaidCacheEntry, CancelOnDrop>;

thread_local! {
    static MERMAID_CACHE: RefCell<MermaidCacheState> = RefCell::new(
        GpuAssetCacheState::new(MAX_MERMAID_CACHE_ENTRIES, MAX_MERMAID_CACHE_BYTES)
    );
    static MERMAID_PARSED_CACHE: RefCell<BoundedLru<MermaidCacheKey, ParsedMermaidDiagram>> =
        RefCell::new(BoundedLru::new(MAX_MERMAID_PARSED_CACHE_ENTRIES));
    static MERMAID_PINS: RefCell<ViewportPinTable<MermaidCacheKey>> =
        RefCell::new(ViewportPinTable::new());
}

pub(crate) fn update_mermaid_row_pins(
    owner: EntityId,
    row_ix: usize,
    keys: &[MermaidCacheKey],
) -> bool {
    MERMAID_PINS.with(|pins| {
        pins.borrow_mut().update_row(owner, row_ix, keys, |key| {
            MERMAID_CACHE.with(|cache| cache.borrow_mut().cache.touch(key));
        })
    })
}

pub(crate) fn prune_mermaid_pins_outside_range(owner: EntityId, keep_range: Range<usize>) -> bool {
    MERMAID_PINS.with(|pins| {
        pins.borrow_mut()
            .prune_owner_outside_range(owner, keep_range, |key| {
                MERMAID_CACHE.with(|cache| cache.borrow_mut().cache.touch(key));
            })
    })
}

pub(crate) fn release_mermaid_owner_pins(owner: EntityId) -> bool {
    MERMAID_PINS.with(|pins| {
        pins.borrow_mut().release_owner(owner, |key| {
            MERMAID_CACHE.with(|cache| cache.borrow_mut().cache.touch(key));
        })
    })
}

pub(crate) fn has_cached_mermaid() -> bool {
    MERMAID_CACHE.with(|cache| !cache.borrow().cache.is_empty())
}

pub(crate) fn evict_offscreen_mermaid(
    now: Instant,
    max_age: Duration,
    cx: &mut App,
) -> Option<Duration> {
    let (retired, next_retry) = MERMAID_PINS.with(|pins| {
        let pins = pins.borrow();

        MERMAID_CACHE.with(|cache| {
            let mut state = cache.borrow_mut();
            let (_, next_retry) = state
                .cache
                .evict_unpinned_older_than(now, max_age, |key| pins.is_pinned(key));
            (state.cache.take_pending_gpu_drops(), next_retry)
        })
    });

    drop_retired_gpu_images(retired, cx);

    next_retry
}

/// Returns total rendered diagram texture bytes currently retained in the thread-local Mermaid cache.
pub fn mermaid_cache_memory_bytes() -> usize {
    MERMAID_CACHE.with(|cache| cache.borrow().cache.total_gpu_bytes())
}

#[cfg(test)]
pub fn compute_mermaid_cache_key(source: &str, theme_fingerprint: u64) -> MermaidCacheKey {
    compute_mermaid_cache_key_with_digest(source, ContentDigest::of_str(source), theme_fingerprint)
}

pub(crate) fn compute_mermaid_cache_key_with_digest(
    source: &str,
    digest: ContentDigest,
    theme_fingerprint: u64,
) -> MermaidCacheKey {
    MermaidCacheKey {
        sip_hash: digest.sip_hash,
        fnv_hash: digest.fnv_hash,
        byte_len: source.len(),
        theme_fingerprint,
    }
}

#[cfg(test)]
pub fn mermaid_cache_stats() -> MermaidCacheStats {
    MERMAID_CACHE.with(|cache| cache.borrow().stats())
}

/// Releases any retired Mermaid GPU atlas textures through GPUI.
pub(crate) fn flush_pending_mermaid_gpu_drops(cx: &mut App) {
    flush_gpu_drops(&MERMAID_CACHE, cx);
}

/// Cancels in-flight Mermaid renders, clears the cache, and releases all GPU atlas textures.
pub fn clear_mermaid_cache(cx: &mut App) {
    MERMAID_PINS.with(|pins| pins.borrow_mut().clear());
    MERMAID_PARSED_CACHE.with(|parsed| {
        let _ = parsed.borrow_mut().clear();
    });
    clear_gpu_cache(&MERMAID_CACHE, cx);
    trim_svg_font_cache_background(cx);
}

#[cfg(test)]
pub fn clear_mermaid_cache_without_app() {
    MERMAID_PINS.with(|pins| pins.borrow_mut().clear());
    MERMAID_PARSED_CACHE.with(|parsed| {
        let _ = parsed.borrow_mut().clear();
    });
    MERMAID_CACHE.with(|cache| {
        let _ = cache.borrow_mut().clear();
    });
}

/// Returns previously parsed logical dimensions `(width, height)` for a Mermaid diagram even after
/// its GPU bitmap has been evicted off-screen so loading placeholders avoid layout shift.
pub(crate) fn peek_mermaid_dimensions(
    source: &SharedString,
    digest: Option<ContentDigest>,
    theme: &Theme,
) -> Option<(u32, u32)> {
    let fingerprint = compute_mermaid_theme_fingerprint(theme);
    let digest = digest.unwrap_or_else(|| ContentDigest::of_str(source));
    let key = compute_mermaid_cache_key_with_digest(source, digest, fingerprint);

    MERMAID_PARSED_CACHE.with(|parsed| {
        parsed
            .borrow()
            .peek(&key)
            .map(|entry| (entry.natural_width, entry.natural_height))
    })
}

/// Read-only cache lookup used during `render()`. On cache miss, pushes a `MermaidRenderRequest`
/// into `pending` without running any parsing on the UI thread.
pub(crate) fn peek_or_queue_mermaid(
    source: &SharedString,
    digest: Option<ContentDigest>,
    theme: &Theme,
    pending: &mut Vec<MermaidRenderRequest>,
) -> Option<MermaidCacheEntry> {
    if source.len() > MAX_MERMAID_SOURCE_BYTES {
        return Some(MermaidCacheEntry::Failed(SharedString::from(format!(
            "Diagram exceeds {} KiB size limit",
            MAX_MERMAID_SOURCE_BYTES / 1024
        ))));
    }

    let fingerprint = compute_mermaid_theme_fingerprint(theme);
    let digest = digest.unwrap_or_else(|| ContentDigest::of_str(source));
    let key = compute_mermaid_cache_key_with_digest(source, digest, fingerprint);
    record_rendered_mermaid_pin(key);

    match MERMAID_CACHE.with(|cache| cache.borrow_mut().peek_status_lru(&key)) {
        AssetPeek::Hit(entry) => return Some(entry),
        AssetPeek::InFlight => return None,
        AssetPeek::Miss => {}
    }

    let cached_parsed =
        MERMAID_PARSED_CACHE.with(|parsed| parsed.borrow_mut().get_lru(&key).cloned());

    push_unique_pending(
        pending,
        Some(MAX_QUEUED_MERMAID_JOBS),
        key,
        |req| req.key,
        || MermaidRenderRequest {
            key,
            source: source.clone(),
            theme: MermaidThemeSnapshot::from_theme(theme),
            cached_parsed,
        },
    );

    None
}

/// Dispatches deduplicated Mermaid render jobs through bounded parallel background batches
/// (`<= MAX_CONCURRENT_MERMAID_JOBS` concurrent renders per batch) and GPU texture cleanup.
pub fn dispatch_mermaid_requests<T: 'static>(
    requests: Vec<MermaidRenderRequest>,
    entity: WeakEntity<T>,
    cx: &mut App,
) {
    let needs_font_trim = requests.iter().any(|req| req.cached_parsed.is_none());
    let svg_renderer = cx.svg_renderer();

    let dispatched = dispatch_gpu_asset_batch_with_hook(
        &MERMAID_CACHE,
        requests,
        MAX_QUEUED_MERMAID_JOBS,
        MAX_CONCURRENT_MERMAID_JOBS,
        entity,
        cx,
        |req| req.key,
        || {
            let control = OperationControl::new();
            (CancelOnDrop(control.clone()), control)
        },
        move |req, control| {
            let entry = match catch_unwind(AssertUnwindSafe(|| match req.cached_parsed {
                Some(parsed) => rasterize_parsed_mermaid_blocking(parsed, &svg_renderer),
                None => render_mermaid_blocking(&req.source, &req.theme, &svg_renderer, control),
            })) {
                Ok(Ok(diagram)) => MermaidCacheEntry::Ready(diagram),
                Ok(Err(err)) => MermaidCacheEntry::Failed(SharedString::from(err)),
                Err(_) => {
                    MermaidCacheEntry::Failed(SharedString::new_static("Mermaid renderer panicked"))
                }
            };

            (req.key, entry)
        },
        |key, entry| {
            let MermaidCacheEntry::Ready(diagram) = entry else {
                return false;
            };

            MERMAID_PARSED_CACHE.with(|parsed| {
                let _ = parsed.borrow_mut().insert(*key, diagram.to_parsed(), 1);
            });

            MERMAID_PINS.with(|pins| !pins.borrow().is_pinned(key))
        },
    );

    if dispatched && needs_font_trim {
        schedule_svg_font_cache_trim(cx);
    }
}

/// Fast-path re-rasterization from a cached `ParsedMermaidDiagram` without re-running Mermaid
/// layout or font lookup.
pub fn rasterize_parsed_mermaid_blocking(
    parsed: ParsedMermaidDiagram,
    svg_renderer: &SvgRenderer,
) -> Result<RenderedMermaidDiagram, String> {
    let render_image = svg_renderer
        .render_parsed(&parsed.parsed_svg, 1.0)
        .map_err(|err| format!("SVG rasterization failed: {err}"))?;
    let (dev_w, dev_h) = render_image_pixel_size(&render_image);
    let gpu_bytes = (dev_w as usize)
        .saturating_mul(dev_h as usize)
        .saturating_mul(4);

    Ok(RenderedMermaidDiagram {
        parsed_svg: parsed.parsed_svg,
        render_image,
        natural_width: parsed.natural_width,
        natural_height: parsed.natural_height,
        gpu_bytes,
        background_rgba: parsed.background_rgba,
    })
}

/// Renders a Mermaid diagram synchronously to a parsed SVG and Retina `Arc<RenderImage>`.
pub fn render_mermaid_blocking(
    source: &str,
    theme: &MermaidThemeSnapshot,
    svg_renderer: &SvgRenderer,
    control: OperationControl,
) -> Result<RenderedMermaidDiagram, String> {
    let trimmed = source.trim();

    if trimmed.is_empty() {
        return Err("Empty Mermaid diagram".to_string());
    }
    if source.len() > MAX_MERMAID_SOURCE_BYTES {
        return Err(format!(
            "Diagram exceeds {} KiB size limit",
            MAX_MERMAID_SOURCE_BYTES / 1024
        ));
    }

    let parser = SemanticParser::new().with_site_config(theme.to_mermaid_config());
    let renderer = Renderer::new().with_semantic_parser(parser);

    let svg_request = SvgRequest {
        environment: build_svg_environment(svg_renderer),
        options: SvgRenderOptions::default(),
        debug: SvgDebugOptions::default(),
        pipeline: Some(SvgPipeline::resvg_safe()),
        ..SvgRequest::default()
    };

    let output = renderer
        .render(RenderRequest::svg(trimmed, control, svg_request))
        .map_err(|err| err.to_string())?;

    let RenderOutput::Svg(Some(svg_output)) = output else {
        return Err("Unrecognized Mermaid diagram syntax".to_string());
    };

    let parsed = svg_renderer
        .parse_svg(svg_output.svg().as_bytes())
        .map_err(|err| format!("SVG parse failed: {err}"))?;
    let render_image = svg_renderer
        .render_parsed(&parsed, 1.0)
        .map_err(|err| format!("SVG rasterization failed: {err}"))?;
    let (dev_w, dev_h) = render_image_pixel_size(&render_image);

    // `SvgRenderer::render_parsed(..., 1.0)` rasterizes at `SMOOTH_SVG_SCALE_FACTOR` (2.0).
    let natural_width = ((dev_w as f32) / 2.0).round().max(1.0) as u32;
    let natural_height = ((dev_h as f32) / 2.0).round().max(1.0) as u32;
    let gpu_bytes = (dev_w as usize)
        .saturating_mul(dev_h as usize)
        .saturating_mul(4);

    Ok(RenderedMermaidDiagram {
        parsed_svg: Arc::new(parsed),
        render_image,
        natural_width,
        natural_height,
        gpu_bytes,
        background_rgba: theme.background_rgba,
    })
}

/// Re-rasterizes a cached `ParsedSvg` at a target logical scale factor (1.0 / 2.0 / 4.0)
/// for crisp vector zooming inside the Lightbox.
pub fn rasterize_mermaid_at_scale(
    parsed_svg: &ParsedSvg,
    scale_factor: f32,
    svg_renderer: &SvgRenderer,
) -> Result<Arc<RenderImage>, String> {
    svg_renderer
        .render_parsed(parsed_svg, scale_factor.clamp(1.0, 4.0))
        .map_err(|err| format!("SVG zoom rasterization failed: {err}"))
}

/// Encodes an already-rasterized `RenderImage` into raw PNG bytes composited over
/// `background_rgba` without re-rasterizing the source SVG.
pub fn encode_render_image_png_bytes(
    render_image: &RenderImage,
    background_rgba: [u8; 4],
) -> Result<Vec<u8>, String> {
    let (width, height) = render_image_pixel_size(render_image);
    let bgra = render_image
        .as_bytes(0)
        .ok_or_else(|| "Missing rendered frame".to_string())?;
    let mut rgba_bytes = bgra.to_vec();
    let [bg_r, bg_g, bg_b, _] = background_rgba;

    for pixel in rgba_bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
        let a = u16::from(pixel[3]);

        if a < 255 {
            let inv = 255 - a;
            pixel[0] = ((u16::from(pixel[0]) * a + u16::from(bg_r) * inv + 127) / 255) as u8;
            pixel[1] = ((u16::from(pixel[1]) * a + u16::from(bg_g) * inv + 127) / 255) as u8;
            pixel[2] = ((u16::from(pixel[2]) * a + u16::from(bg_b) * inv + 127) / 255) as u8;
            pixel[3] = 255;
        }
    }

    let img_buf = RgbaImage::from_raw(width, height, rgba_bytes)
        .ok_or_else(|| "Invalid RGBA buffer dimensions".to_string())?;
    let mut png_bytes = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img_buf)
        .write_to(&mut png_bytes, ImageFormat::Png)
        .map_err(|err| format!("Failed to encode PNG: {err}"))?;

    Ok(png_bytes.into_inner())
}

/// Encodes an already-rasterized `RenderImage` into a GPUI `Image` composited over
/// `background_rgba` without re-rasterizing the source SVG.
pub fn encode_render_image_png_for_clipboard(
    render_image: &RenderImage,
    background_rgba: [u8; 4],
) -> Result<GpuiImage, String> {
    Ok(GpuiImage::from_bytes(
        GpuiImageFormat::Png,
        encode_render_image_png_bytes(render_image, background_rgba)?,
    ))
}

fn build_svg_environment(svg_renderer: &SvgRenderer) -> SvgEnvironment {
    let base = SvgEnvironment::deterministic();

    let Ok(profile_id) = MeasurementProfileId::new("gpui-svg-host") else {
        return base;
    };
    let Ok(identity) = TextMeasurementProfileIdentity::new(profile_id, "gpui-svg-renderer-v1")
    else {
        return base;
    };

    let measurer = Arc::new(GpuiSvgTextMeasurer {
        svg_renderer: svg_renderer.clone(),
        cache: Mutex::new(FxHashMap::default()),
    });
    let policy = TextMeasurementPolicy::host_display(identity, measurer, TextMeasurementPhase::ALL);
    base.with_text_measurement_policy(policy)
}

struct GpuiSvgTextMeasurer {
    svg_renderer: SvgRenderer,
    cache: Mutex<FxHashMap<u64, f64>>,
}

impl GpuiSvgTextMeasurer {
    fn measure_single_line(&self, text: &str, style: &TextStyle) -> Option<f64> {
        if text.is_empty() {
            return Some(0.0);
        }

        let family = style
            .font_family
            .as_deref()
            .filter(|val| !val.trim().is_empty())
            .unwrap_or(MERMAID_FONT_STACK);

        let weight = style.font_weight.as_deref().unwrap_or("400");
        let font_style = style.font_style.as_deref().unwrap_or("normal");
        let size = (style.font_size as f32).clamp(4.0, 256.0);
        let size_hundredths = (size * 100.0).round() as u32;

        let mut cache_key = FNV_OFFSET_BASIS;
        fnv_mix(&mut cache_key, &size_hundredths.to_le_bytes());

        for field in [text, family, weight, font_style] {
            fnv_mix(&mut cache_key, field.as_bytes());
            fnv_mix(&mut cache_key, &[0]);
        }

        if let Some(&cached) = self.cache.lock().get(&cache_key) {
            return Some(cached);
        }

        let width = self
            .svg_renderer
            .measure_text_width(
                text,
                &SvgTextFont {
                    family,
                    size,
                    weight,
                    style: font_style,
                },
            )
            .ok()
            .map(f64::from)
            .filter(|val| val.is_finite() && *val >= 0.0)?;

        let mut guard = self.cache.lock();

        if guard.len() >= 1024 {
            guard.clear();
        }

        guard.insert(cache_key, width);

        Some(width)
    }
}

impl HostTextMeasurer for GpuiSvgTextMeasurer {
    fn measure(&self, request: HostTextMeasurementRequest<'_>) -> HostMeasurementResult {
        match request.operation {
            TextMeasurementOperation::ComputedLength
            | TextMeasurementOperation::SimpleBBoxWidth
            | TextMeasurementOperation::RawBBoxWidth
            | TextMeasurementOperation::TspanBBoxWidth
            | TextMeasurementOperation::WrapProbeBBoxWidth
            | TextMeasurementOperation::BoundingClientRectWidth => {
                if request.text.contains('\n') {
                    return Ok(None);
                }
                Ok(self
                    .measure_single_line(request.text, request.style)
                    .map(HostTextMeasurement::Length))
            }
            TextMeasurementOperation::Measure if request.max_width.is_none() => {
                let mut max_w: f64 = 0.0;
                let mut lines = 0usize;

                for line in request.text.split('\n') {
                    lines += 1;
                    let Some(w) = self.measure_single_line(line, request.style) else {
                        return Ok(None);
                    };
                    max_w = max_w.max(w);
                }

                let line_count = lines.max(1);
                let line_height = request.style.font_size.max(1.0) * 1.25;

                Ok(Some(HostTextMeasurement::Metrics(TextMetrics {
                    width: max_w,
                    height: (line_count as f64) * line_height,
                    line_count,
                })))
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_flowchart_with_cjk_labels_and_handles_invalid_syntax_gracefully() {
        let svg_renderer = SvgRenderer::new(Arc::new(()));
        let theme = MermaidThemeSnapshot::from_theme(&Theme::default_light());

        let valid = "flowchart LR\n  A[用户输入] --> B[后台渲染]\n  B --> C[画布显示]";
        let rendered =
            render_mermaid_blocking(valid, &theme, &svg_renderer, OperationControl::new())
                .expect("valid CJK mermaid flowchart should render");
        assert!(rendered.natural_width >= 40);
        assert!(rendered.natural_height >= 20);
        assert!(rendered.gpu_bytes > 0);
        let zoomed = rasterize_mermaid_at_scale(&rendered.parsed_svg, 2.0, &svg_renderer)
            .expect("2x re-rasterization should succeed");
        assert!(i32::from(zoomed.size(0).width) > i32::from(rendered.render_image.size(0).width));

        let _ = svg_renderer.trim_font_cache();
        assert!(!svg_renderer.trim_font_cache());
        let rerendered =
            render_mermaid_blocking(valid, &theme, &svg_renderer, OperationControl::new())
                .expect("mermaid flowchart should render again after trimming font cache");
        assert_eq!(rerendered.natural_width, rendered.natural_width);
        assert_eq!(rerendered.natural_height, rendered.natural_height);

        // Fast-path re-rasterization from the retained ParsedSvg matches dimensions without fonts.
        let _ = svg_renderer.trim_font_cache();
        let fast = rasterize_parsed_mermaid_blocking(rendered.to_parsed(), &svg_renderer)
            .expect("fast re-rasterization from cached ParsedSvg should succeed");
        assert_eq!(fast.natural_width, rendered.natural_width);
        assert_eq!(fast.natural_height, rendered.natural_height);
        assert!(!svg_renderer.trim_font_cache());

        let invalid = "not_a_valid_diagram_kind_xyz\n  ??? -> !!!";

        assert!(
            render_mermaid_blocking(invalid, &theme, &svg_renderer, OperationControl::new())
                .is_err(),
            "invalid diagram must return error for source fallback"
        );
    }

    #[test]
    fn lru_eviction_queues_retired_mermaid_gpu_textures() {
        clear_mermaid_cache_without_app();
        let svg_renderer = SvgRenderer::new(Arc::new(()));
        let theme = MermaidThemeSnapshot::from_theme(&Theme::default_light());

        let rendered = render_mermaid_blocking(
            "flowchart LR\nA-->B",
            &theme,
            &svg_renderer,
            OperationControl::new(),
        )
        .expect("render sample");

        let total_inserted = MAX_MERMAID_CACHE_ENTRIES + 4;

        MERMAID_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();

            for idx in 0..total_inserted {
                let key = compute_mermaid_cache_key(&format!("graph TD\nN{idx}-->M{idx}"), 1);
                cache
                    .cache
                    .insert(key, MermaidCacheEntry::Ready(rendered.clone()));
            }
        });

        let stats = mermaid_cache_stats();
        assert!(stats.entries <= MAX_MERMAID_CACHE_ENTRIES);
        assert!(stats.total_gpu_bytes <= MAX_MERMAID_CACHE_BYTES);
        assert!(stats.pending_gpu_drops >= 4);
        assert_eq!(stats.entries + stats.pending_gpu_drops, total_inserted);
        clear_mermaid_cache_without_app();
    }
}
