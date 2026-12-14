//! Pure-Rust Mermaid diagram rendering powered by `merman` (`resvg_safe` SVG pipeline) and
//! GPUI's built-in `SvgRenderer` (system fonts, CJK/Emoji fallback, Retina rasterization).
//!
//! All parsing, layout, text measurement, and SVG rasterization execute on GPUI's background
//! executor. Render passes perform strictly read-only cache peeks. Retired `Arc<RenderImage>`
//! handles from LRU eviction or cache clears are dropped via `cx.drop_image(...)`
//! so Metal sprite atlas memory remains bounded.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::hash::Hash;
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Hsla, Image as GpuiImage, ImageFormat as GpuiImageFormat, ParsedSvg, RenderImage, Rgba,
    SharedString, SvgRenderer, SvgTextFont, WeakEntity, Window,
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
use nmd_ui::Theme;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde_json::{Map, Value};

use crate::cache_util::{BoundedGpuCache, ContentDigest, FNV_OFFSET_BASIS, GpuCacheEntry, fnv_mix};

pub const MAX_MERMAID_SOURCE_BYTES: usize = 64 * 1024;
pub const MAX_MERMAID_CACHE_ENTRIES: usize = 64;
pub const MAX_MERMAID_CACHE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_QUEUED_MERMAID_JOBS: usize = 32;
pub const MAX_CONCURRENT_MERMAID_JOBS: usize = 2;

#[cfg(target_os = "macos")]
const MERMAID_FONT_STACK: &str = r#"-apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", "Hiragino Sans GB", Inter, sans-serif"#;

#[cfg(windows)]
const MERMAID_FONT_STACK: &str = r#""Segoe UI Variable Text", "Segoe UI", "Microsoft YaHei UI", "Microsoft YaHei", Inter, sans-serif"#;

#[cfg(not(any(target_os = "macos", windows)))]
const MERMAID_FONT_STACK: &str =
    r#"Inter, "Noto Sans CJK SC", "Noto Sans", "DejaVu Sans", sans-serif"#;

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

fn mix_hsla(hash: &mut u64, color: Hsla) {
    fnv_mix(hash, &color.h.to_bits().to_le_bytes());
    fnv_mix(hash, &color.s.to_bits().to_le_bytes());
    fnv_mix(hash, &color.l.to_bits().to_le_bytes());
    fnv_mix(hash, &color.a.to_bits().to_le_bytes());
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
        let canvas_base = opaque_base(theme.bg_panel, dark_mode);
        let fg_primary_rgba = composite_rgba(Rgba::from(theme.fg_primary), canvas_base);
        let fg_muted_rgba = composite_rgba(Rgba::from(theme.fg_muted), canvas_base);
        let accent_rgba = composite_rgba(Rgba::from(theme.accent), canvas_base);

        let primary_fill = composite_rgba(Rgba::from(theme.bg_control), canvas_base);

        let primary_border = blend_rgba(
            canvas_base,
            fg_muted_rgba,
            if dark_mode { 0.42 } else { 0.34 },
        );

        let secondary_fill = blend_rgba(
            canvas_base,
            accent_rgba,
            if dark_mode { 0.14 } else { 0.08 },
        );

        let tertiary_fill = blend_rgba(
            canvas_base,
            fg_muted_rgba,
            if dark_mode { 0.14 } else { 0.06 },
        );

        let cluster_fill = blend_rgba(
            canvas_base,
            fg_primary_rgba,
            if dark_mode { 0.04 } else { 0.025 },
        );

        let cluster_border_rgba = blend_rgba(
            canvas_base,
            fg_muted_rgba,
            if dark_mode { 0.30 } else { 0.24 },
        );

        let background_rgba = rgba_bytes(canvas_base);
        let background = rgba_hex(canvas_base);
        let primary_color = rgba_hex(primary_fill);
        let primary_text_color = rgba_hex(fg_primary_rgba);
        let primary_border_color = rgba_hex(primary_border);
        let secondary_color = rgba_hex(secondary_fill);
        let tertiary_color = rgba_hex(tertiary_fill);
        let line_color = rgba_hex(fg_muted_rgba);
        let text_color = rgba_hex(fg_primary_rgba);
        let cluster_bg = rgba_hex(cluster_fill);
        let cluster_border = rgba_hex(cluster_border_rgba);
        let note_bg = rgba_hex(composite_rgba(Rgba::from(theme.warn_soft), canvas_base));
        let note_border = rgba_hex(composite_rgba(Rgba::from(theme.warn), canvas_base));
        let accent_color = rgba_hex(accent_rgba);
        let danger_color = rgba_hex(composite_rgba(Rgba::from(theme.danger_soft), canvas_base));
        let font_family = mermaid_font_stack_for_ui_font(theme.ui_font_family.as_ref());
        let fingerprint = compute_mermaid_theme_fingerprint(theme);

        Self {
            dark_mode,
            fingerprint,
            background_rgba,
            background,
            primary_color,
            primary_text_color,
            primary_border_color,
            secondary_color,
            tertiary_color,
            line_color,
            text_color,
            cluster_bg,
            cluster_border,
            note_bg,
            note_border,
            accent_color,
            danger_color,
            font_family,
        }
    }

    fn to_mermaid_config(&self) -> MermaidConfig {
        let mut vars = Map::new();

        vars.insert("darkMode".to_string(), Value::Bool(self.dark_mode));

        vars.insert(
            "fontFamily".to_string(),
            Value::String(self.font_family.clone()),
        );

        vars.insert("fontSize".to_string(), Value::String("13px".to_string()));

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
            vars.insert(key.to_string(), Value::String(val.clone()));
        }

        let mut root = Map::new();

        root.insert("theme".to_string(), Value::String("base".to_string()));
        root.insert("darkMode".to_string(), Value::Bool(self.dark_mode));

        root.insert(
            "fontFamily".to_string(),
            Value::String(self.font_family.clone()),
        );

        root.insert("themeVariables".to_string(), Value::Object(vars));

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

fn opaque_base(color: Hsla, dark_mode: bool) -> Rgba {
    let fallback = if dark_mode {
        Rgba {
            r: 0.08,
            g: 0.08,
            b: 0.10,
            a: 1.0,
        }
    } else {
        Rgba {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 1.0,
        }
    };

    composite_rgba(Rgba::from(color), fallback)
}

fn composite_rgba(fg: Rgba, bg: Rgba) -> Rgba {
    let alpha = fg.a.clamp(0.0, 1.0);
    let inv = 1.0 - alpha;

    Rgba {
        r: (fg.r * alpha + bg.r * inv).clamp(0.0, 1.0),
        g: (fg.g * alpha + bg.g * inv).clamp(0.0, 1.0),
        b: (fg.b * alpha + bg.b * inv).clamp(0.0, 1.0),
        a: 1.0,
    }
}

fn blend_rgba(base: Rgba, overlay: Rgba, ratio: f32) -> Rgba {
    let t = ratio.clamp(0.0, 1.0);
    let inv = 1.0 - t;

    Rgba {
        r: (base.r * inv + overlay.r * t).clamp(0.0, 1.0),
        g: (base.g * inv + overlay.g * t).clamp(0.0, 1.0),
        b: (base.b * inv + overlay.b * t).clamp(0.0, 1.0),
        a: 1.0,
    }
}

fn rgba_bytes(rgba: Rgba) -> [u8; 4] {
    let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8;

    [r, g, b, 255]
}

fn rgba_hex(rgba: Rgba) -> String {
    let [r, g, b, _] = rgba_bytes(rgba);

    format!("#{r:02x}{g:02x}{b:02x}")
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

impl MermaidCacheEntry {
    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Ready(diagram) => diagram.gpu_bytes.max(128),
            Self::Failed(_) => 128,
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MermaidCacheStats {
    pub entries: usize,
    pub total_gpu_bytes: usize,
    pub in_flight: usize,
    pub pending_gpu_drops: usize,
}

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
}

impl GpuCacheEntry for MermaidCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize {
        self.estimated_bytes()
    }

    fn into_render_image(self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready(diagram) => Some(diagram.render_image),
            Self::Failed(_) => None,
        }
    }
}

struct QueuedMermaidJob {
    req: MermaidRenderRequest,
    control: OperationControl,
    svg_renderer: SvgRenderer,
    notify: Box<dyn FnOnce(&mut App) + Send>,
}

enum MermaidPeek {
    Hit(MermaidCacheEntry),
    InFlight,
    Miss,
}

struct MermaidCacheState {
    cache: BoundedGpuCache<MermaidCacheKey, MermaidCacheEntry>,
    in_flight: FxHashMap<MermaidCacheKey, OperationControl>,
    pending_queue: VecDeque<QueuedMermaidJob>,
    active_workers: usize,
}

impl MermaidCacheState {
    fn new() -> Self {
        Self {
            cache: BoundedGpuCache::new(MAX_MERMAID_CACHE_ENTRIES, MAX_MERMAID_CACHE_BYTES),
            in_flight: FxHashMap::default(),
            pending_queue: VecDeque::new(),
            active_workers: 0,
        }
    }

    fn peek_status(&mut self, key: &MermaidCacheKey) -> MermaidPeek {
        if let Some(entry) = self.cache.get_lru(key) {
            MermaidPeek::Hit(entry)
        } else if self.in_flight.contains_key(key) {
            MermaidPeek::InFlight
        } else {
            MermaidPeek::Miss
        }
    }

    fn clear(&mut self) {
        for (_, control) in self.in_flight.drain() {
            control.cancel();
        }

        self.pending_queue.clear();
        self.cache.clear();
    }
}

thread_local! {
    static MERMAID_CACHE: RefCell<MermaidCacheState> = RefCell::new(MermaidCacheState::new());
}

struct MermaidWorkerGuard;

impl Drop for MermaidWorkerGuard {
    fn drop(&mut self) {
        MERMAID_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();

            cache.active_workers = cache.active_workers.saturating_sub(1);
        });
    }
}

struct MermaidInFlightGuard {
    key: Option<MermaidCacheKey>,
}

impl MermaidInFlightGuard {
    fn new(key: MermaidCacheKey) -> Self {
        Self { key: Some(key) }
    }

    fn disarm(&mut self) {
        self.key = None;
    }
}

impl Drop for MermaidInFlightGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            MERMAID_CACHE.with(|cache| {
                cache.borrow_mut().in_flight.remove(&key);
            });
        }
    }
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
    MERMAID_CACHE.with(|cache| {
        let state = cache.borrow();

        MermaidCacheStats {
            entries: state.cache.len(),
            total_gpu_bytes: state.cache.total_gpu_bytes(),
            in_flight: state.in_flight.len(),
            pending_gpu_drops: state.cache.pending_gpu_drops_len(),
        }
    })
}

/// Releases any retired Mermaid GPU atlas textures through GPUI.
pub(crate) fn flush_pending_mermaid_gpu_drops(cx: &mut App) {
    let retired = MERMAID_CACHE.with(|cache| cache.borrow_mut().cache.take_pending_gpu_drops());

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Cancels in-flight Mermaid renders, clears the cache, and releases all GPU atlas textures.
pub fn clear_mermaid_cache(cx: &mut App) {
    let retired = MERMAID_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        cache.clear();

        cache.cache.take_pending_gpu_drops()
    });

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

#[cfg(test)]
pub fn clear_mermaid_cache_without_app() {
    MERMAID_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        cache.clear();

        let _ = cache.cache.take_pending_gpu_drops();
    });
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

    match MERMAID_CACHE.with(|cache| cache.borrow_mut().peek_status(&key)) {
        MermaidPeek::Hit(entry) => return Some(entry),
        MermaidPeek::InFlight => return None,
        MermaidPeek::Miss => {}
    }

    if pending.len() < MAX_QUEUED_MERMAID_JOBS && !pending.iter().any(|req| req.key == key) {
        pending.push(MermaidRenderRequest {
            key,
            source: source.clone(),
            theme: MermaidThemeSnapshot::from_theme(theme),
        });
    }

    None
}

/// Dispatches deduplicated Mermaid render jobs through a bounded foreground work queue
/// (`<= MAX_CONCURRENT_MERMAID_JOBS` active background workers) and GPU texture cleanup.
pub fn dispatch_mermaid_requests<T: 'static>(
    requests: Vec<MermaidRenderRequest>,
    entity: WeakEntity<T>,
    cx: &mut App,
) {
    flush_pending_mermaid_gpu_drops(cx);

    if requests.is_empty() {
        return;
    }

    let svg_renderer = cx.svg_renderer();

    let workers_to_spawn = MERMAID_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        for req in requests {
            if cache.cache.contains_key(&req.key) || cache.in_flight.contains_key(&req.key) {
                continue;
            }

            if cache.in_flight.len() >= MAX_QUEUED_MERMAID_JOBS {
                break;
            }

            let control = OperationControl::new();
            let weak_for_job = entity.clone();

            cache.in_flight.insert(req.key, control.clone());

            cache.pending_queue.push_back(QueuedMermaidJob {
                req,
                control,
                svg_renderer: svg_renderer.clone(),
                notify: Box::new(move |cx: &mut App| {
                    let _ = weak_for_job.update(cx, |_view, cx| {
                        cx.notify();
                    });
                }),
            });
        }

        let target_workers = cache.pending_queue.len().min(MAX_CONCURRENT_MERMAID_JOBS);
        let to_spawn = target_workers.saturating_sub(cache.active_workers);

        cache.active_workers += to_spawn;

        to_spawn
    });

    if workers_to_spawn == 0 {
        return;
    }

    let bg_executor = cx.background_executor().clone();

    for _ in 0..workers_to_spawn {
        let bg_exec = bg_executor.clone();

        cx.spawn(async move |cx| {
            let _worker_guard = MermaidWorkerGuard;

            loop {
                let next_job =
                    MERMAID_CACHE.with(|cache| cache.borrow_mut().pending_queue.pop_front());

                let Some(job) = next_job else {
                    break;
                };

                let QueuedMermaidJob {
                    req,
                    control,
                    svg_renderer,
                    notify,
                } = job;

                let key = req.key;

                let mut in_flight_guard = MermaidInFlightGuard::new(key);

                let entry = bg_exec
                    .spawn(async move {
                        match catch_unwind(AssertUnwindSafe(|| {
                            render_mermaid_blocking(&req.source, &req.theme, &svg_renderer, control)
                        })) {
                            Ok(Ok(diagram)) => MermaidCacheEntry::Ready(diagram),
                            Ok(Err(err)) => MermaidCacheEntry::Failed(SharedString::from(err)),
                            Err(_) => MermaidCacheEntry::Failed(SharedString::new_static(
                                "Mermaid renderer panicked",
                            )),
                        }
                    })
                    .await;

                let retired = MERMAID_CACHE.with(|cache| {
                    let mut cache = cache.borrow_mut();

                    let still_tracked = cache.in_flight.remove(&key).is_some();

                    in_flight_guard.disarm();

                    if still_tracked {
                        cache.cache.insert(key, entry);
                    } else if let MermaidCacheEntry::Ready(diagram) = entry {
                        cache.cache.queue_gpu_drop(diagram.render_image);
                    }

                    cache.cache.take_pending_gpu_drops()
                });

                cx.update(|cx| {
                    for render_image in retired {
                        cx.drop_image(render_image, None);
                    }

                    notify(cx);
                });
            }
        })
        .detach();
    }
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

    let config = theme.to_mermaid_config();
    let parser = SemanticParser::new().with_site_config(config);
    let renderer = Renderer::new().with_semantic_parser(parser);

    let environment = build_svg_environment(svg_renderer);

    let svg_request = SvgRequest {
        environment,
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

    let svg_str = svg_output.svg();

    let parsed = svg_renderer
        .parse_svg(svg_str.as_bytes())
        .map_err(|err| format!("SVG parse failed: {err}"))?;

    let render_image = svg_renderer
        .render_parsed(&parsed, 1.0)
        .map_err(|err| format!("SVG rasterization failed: {err}"))?;

    let dev_size = render_image.size(0);
    let dev_w = u32::try_from(i32::from(dev_size.width)).unwrap_or(1).max(1);

    let dev_h = u32::try_from(i32::from(dev_size.height))
        .unwrap_or(1)
        .max(1);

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
    let clamped = scale_factor.clamp(1.0, 4.0);

    svg_renderer
        .render_parsed(parsed_svg, clamped)
        .map_err(|err| format!("SVG zoom rasterization failed: {err}"))
}

/// Encodes an already-rasterized `RenderImage` into PNG bytes composited over `background_rgba`
/// without re-rasterizing the source SVG.
pub fn encode_render_image_png_for_clipboard(
    render_image: &RenderImage,
    background_rgba: [u8; 4],
) -> Result<GpuiImage, String> {
    let size = render_image.size(0);
    let width = u32::try_from(i32::from(size.width)).unwrap_or(1).max(1);
    let height = u32::try_from(i32::from(size.height)).unwrap_or(1).max(1);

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

    Ok(GpuiImage::from_bytes(
        GpuiImageFormat::Png,
        png_bytes.into_inner(),
    ))
}

/// Renders a cached `ParsedSvg` into PNG bytes composited over its theme background
/// so clipboard pastes stay readable on any target canvas.
#[cfg(test)]
pub fn rasterize_mermaid_png_for_clipboard(
    parsed_svg: &ParsedSvg,
    background_rgba: [u8; 4],
    svg_renderer: &SvgRenderer,
) -> Result<GpuiImage, String> {
    let render_image = svg_renderer
        .render_parsed(parsed_svg, 1.0)
        .map_err(|err| format!("SVG rasterization failed: {err}"))?;

    encode_render_image_png_for_clipboard(&render_image, background_rgba)
}

fn build_svg_environment(svg_renderer: &SvgRenderer) -> SvgEnvironment {
    let base = SvgEnvironment::deterministic();

    let Ok(profile_id) = MeasurementProfileId::new("gpui-svg-host") else {
        return base;
    };

    let identity = TextMeasurementProfileIdentity::new(profile_id, "gpui-svg-renderer-v1").ok();

    let Some(identity) = identity else {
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
        fnv_mix(&mut cache_key, text.as_bytes());
        fnv_mix(&mut cache_key, &[0]);
        fnv_mix(&mut cache_key, family.as_bytes());
        fnv_mix(&mut cache_key, &[0]);
        fnv_mix(&mut cache_key, weight.as_bytes());
        fnv_mix(&mut cache_key, &[0]);
        fnv_mix(&mut cache_key, font_style.as_bytes());

        if let Some(&cached) = self.cache.lock().get(&cache_key) {
            return Some(cached);
        }

        let svg_font = SvgTextFont {
            family,
            size,
            weight,
            style: font_style,
        };

        let width = self
            .svg_renderer
            .measure_text_width(text, &svg_font)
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

                    if w > max_w {
                        max_w = w;
                    }
                }

                let line_count = lines.max(1);
                let line_height = (request.style.font_size.max(1.0)) * 1.25;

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
    fn mermaid_language_detection_matches_mermaid_and_mmd() {
        assert!(is_mermaid_language(Some(&SharedString::from("mermaid"))));
        assert!(is_mermaid_language(Some(&SharedString::from("Mermaid"))));
        assert!(is_mermaid_language(Some(&SharedString::from("mmd"))));
        assert!(!is_mermaid_language(Some(&SharedString::from("rust"))));
        assert!(!is_mermaid_language(None));
    }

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

        let invalid = "not_a_valid_diagram_kind_xyz\n  ??? -> !!!";
        let err = render_mermaid_blocking(invalid, &theme, &svg_renderer, OperationControl::new());

        assert!(
            err.is_err(),
            "invalid diagram must return error for source fallback"
        );
    }

    #[test]
    fn oversized_mermaid_source_is_rejected_before_parsing() {
        let svg_renderer = SvgRenderer::new(Arc::new(()));
        let theme = MermaidThemeSnapshot::from_theme(&Theme::default_dark());
        let huge = format!("flowchart TD\n{}", "A --> B\n".repeat(10_000));

        assert!(huge.len() > MAX_MERMAID_SOURCE_BYTES);

        let result = render_mermaid_blocking(&huge, &theme, &svg_renderer, OperationControl::new());

        assert!(result.is_err());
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

    #[test]
    fn theme_snapshot_composites_translucent_tokens_with_readable_contrast() {
        let light = MermaidThemeSnapshot::from_theme(&Theme::default_light());
        let dark = MermaidThemeSnapshot::from_theme(&Theme::default_dark());

        // Light node fill must stay bright (composited over light panel) while text stays dark.
        assert_ne!(light.primary_color, light.primary_text_color);
        assert!(
            hex_luminance(&light.primary_color) > 0.80,
            "light node fill must be bright, got {}",
            light.primary_color
        );
        assert!(
            hex_luminance(&light.primary_text_color) < 0.20,
            "light node text must be dark, got {}",
            light.primary_text_color
        );

        // Dark node fill must stay dark (composited over dark panel) while text stays bright.
        assert_ne!(dark.primary_color, dark.primary_text_color);
        assert!(
            hex_luminance(&dark.primary_color) < 0.30,
            "dark node fill must be dark, got {}",
            dark.primary_color
        );
        assert!(
            hex_luminance(&dark.primary_text_color) > 0.80,
            "dark node text must be bright, got {}",
            dark.primary_text_color
        );

        let svg_renderer = SvgRenderer::new(Arc::new(()));

        let sample = concat!(
            "flowchart TD\n",
            "  N1[\"1. 用户下单\"] --> N2[\"2. 订单校验\"]\n",
            "  N2 --> N3[\"3. 风控检测\"]\n",
            "  N3 -->|异常| N4[\"4. 订单拦截\"]\n",
            "  N3 -->|通过| N5[\"5. 锁定库存\"]\n",
            "  N5 -->|不足| N6[\"6. 库存不足通知\"]\n",
            "  N5 -->|充足| N7[\"7. 发起支付\"]\n"
        );

        for snap in [&light, &dark] {
            let rendered =
                render_mermaid_blocking(sample, snap, &svg_renderer, OperationControl::new())
                    .expect("render flowchart");

            let pixels = rendered
                .render_image
                .as_bytes(0)
                .expect("rendered bgra bytes");

            let mut bright_opaque = 0usize;
            let mut dark_opaque = 0usize;

            for px in pixels.as_chunks::<4>().0 {
                if px[3] > 200 {
                    let luma = 0.2126 * f32::from(px[2])
                        + 0.7152 * f32::from(px[1])
                        + 0.0722 * f32::from(px[0]);

                    if luma > 180.0 {
                        bright_opaque += 1;
                    } else if luma < 80.0 {
                        dark_opaque += 1;
                    }
                }
            }

            assert!(
                bright_opaque > 0 && dark_opaque > 0,
                "rendered diagram must contain both bright and dark pixels (bright={bright_opaque}, dark={dark_opaque})"
            );

            let png = rasterize_mermaid_png_for_clipboard(
                &rendered.parsed_svg,
                rendered.background_rgba,
                &svg_renderer,
            )
            .expect("clipboard png export");

            assert!(!png.bytes().is_empty());
        }
    }

    fn hex_luminance(hex: &str) -> f32 {
        let stripped = hex.trim_start_matches('#');
        let r = u8::from_str_radix(&stripped[0..2], 16).unwrap_or(0) as f32 / 255.0;
        let g = u8::from_str_radix(&stripped[2..4], 16).unwrap_or(0) as f32 / 255.0;
        let b = u8::from_str_radix(&stripped[4..6], 16).unwrap_or(0) as f32 / 255.0;

        0.2126 * r + 0.7152 * g + 0.0722 * b
    }
}
