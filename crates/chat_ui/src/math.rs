//! Pure-Rust LaTeX math rendering powered by `katex-native` (`katex-rs`) and workspace `resvg`.
//!
//! All TeX parsing, KaTeX layout, and 2x Retina SVG rasterization execute on GPUI's background
//! executor. Render passes perform strictly read-only cache peeks (`BoundedGpuCache::peek`) with
//! zero LRU mutation and zero `Mutex`/`RwLock` contention. Completed batches coalesce into at most
//! one `cx.notify()` per batch, and retired `Arc<RenderImage>` handles are released via
//! `cx.drop_image(...)` to keep GPU sprite atlas memory bounded.

use std::cell::RefCell;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};

use gpui::{App, Hsla, RenderImage, Rgba, SharedString, WeakEntity};
use image::{Frame, RgbaImage};
use katex_native::katex::KatexContext;
use katex_native::{FONTS as KATEX_FONTS, svg as katex_svg};
use nmd_ui::Theme;
use resvg::tiny_skia;
use resvg::usvg::{self, fontdb};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use crate::cache_util::{
    BoundedGpuCache, ContentDigest, GpuCacheEntry, composite_rgba, opaque_base, rgba_bytes,
};

pub const MAX_MATH_SOURCE_BYTES: usize = 16 * 1024;
pub const MAX_MATH_CACHE_ENTRIES: usize = 512;
pub const MAX_MATH_CACHE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_QUEUED_MATH_JOBS: usize = 128;
pub const MAX_CONCURRENT_MATH_JOBS: usize = 4;

const MATH_RASTER_SCALE: f32 = 2.0;
const MAX_MATH_RASTER_EDGE_PX: u32 = 4096;
const MAX_MATH_RASTER_PIXELS: u64 = 8_000_000;

static KATEX_CTX: OnceLock<KatexContext> = OnceLock::new();
static MATH_SVG_OPTIONS: OnceLock<usvg::Options<'static>> = OnceLock::new();

fn katex_context() -> &'static KatexContext {
    KATEX_CTX.get_or_init(KatexContext::default)
}

fn math_svg_options() -> &'static usvg::Options<'static> {
    MATH_SVG_OPTIONS.get_or_init(|| {
        let mut db = fontdb::Database::new();

        for file in KATEX_FONTS {
            db.push_face_info(fontdb::FaceInfo {
                id: fontdb::ID::dummy(),
                source: fontdb::Source::Binary(Arc::new(file.data)),
                index: 0,
                families: vec![(
                    file.font.family.name().to_owned(),
                    fontdb::Language::English_UnitedStates,
                )],
                post_script_name: file.postscript_name(),
                style: if file.font.italic {
                    fontdb::Style::Italic
                } else {
                    fontdb::Style::Normal
                },
                weight: if file.font.bold {
                    fontdb::Weight::BOLD
                } else {
                    fontdb::Weight::NORMAL
                },
                stretch: fontdb::Stretch::Normal,
                monospaced: false,
            });
        }

        // Load system fonts so `\text{...}` with CJK or non-Latin glyphs falls back cleanly.
        db.load_system_fonts();

        usvg::Options {
            fontdb: Arc::new(db),
            ..usvg::Options::default()
        }
    })
}

/// Logical CSS-pixel geometry of a rendered formula, including baseline metrics for inline flow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MathMetrics {
    pub width_px: f32,
    pub height_px: f32,
    pub baseline_px: f32,
    pub depth_px: f32,
}

/// Cached 2x Retina raster output for one LaTeX formula under one style tuple.
#[derive(Clone)]
pub struct RenderedMath {
    pub render_image: Arc<RenderImage>,
    pub metrics: MathMetrics,
    pub gpu_bytes: usize,
}

impl fmt::Debug for RenderedMath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderedMath")
            .field("metrics", &self.metrics)
            .field("gpu_bytes", &self.gpu_bytes)
            .finish()
    }
}

#[derive(Clone)]
pub enum MathCacheEntry {
    Ready(RenderedMath),
    Failed(SharedString),
}

impl GpuCacheEntry for MathCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize {
        match self {
            Self::Ready(math) => math.gpu_bytes.max(128),
            Self::Failed(_) => 128,
        }
    }

    fn into_render_image(self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready(math) => Some(math.render_image),
            Self::Failed(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MathCacheKey {
    sip_hash: u64,
    fnv_hash: u64,
    byte_len: usize,
    display_mode: bool,
    font_size_hundredths: u32,
    fg_rgba: u32,
}

/// Pending asynchronous math render job collected during render and dispatched afterward.
#[derive(Clone)]
pub struct MathRenderRequest {
    pub key: MathCacheKey,
    pub latex: SharedString,
    pub display_mode: bool,
    pub font_size_px: f32,
    pub fg_rgba: u32,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MathCacheStats {
    pub entries: usize,
    pub total_gpu_bytes: usize,
    pub in_flight: usize,
    pub pending_gpu_drops: usize,
}

enum MathPeek {
    Hit(MathCacheEntry),
    InFlight,
    Miss,
}

struct MathCacheState {
    cache: BoundedGpuCache<MathCacheKey, MathCacheEntry>,
    in_flight: FxHashSet<MathCacheKey>,
    generation: u64,
}

impl MathCacheState {
    fn new() -> Self {
        Self {
            cache: BoundedGpuCache::new(MAX_MATH_CACHE_ENTRIES, MAX_MATH_CACHE_BYTES),
            in_flight: FxHashSet::default(),
            generation: 0,
        }
    }

    fn peek_status(&self, key: &MathCacheKey) -> MathPeek {
        if let Some(entry) = self.cache.peek(key) {
            MathPeek::Hit(entry)
        } else if self.in_flight.contains(key) {
            MathPeek::InFlight
        } else {
            MathPeek::Miss
        }
    }

    fn clear(&mut self) {
        self.in_flight.clear();
        self.cache.clear();

        self.generation = self.generation.wrapping_add(1);
    }
}

thread_local! {
    static MATH_CACHE: RefCell<MathCacheState> = RefCell::new(MathCacheState::new());
}

struct MathInFlightBatchGuard {
    generation: u64,
    keys: Vec<MathCacheKey>,
}

impl MathInFlightBatchGuard {
    fn new(generation: u64, keys: Vec<MathCacheKey>) -> Self {
        Self { generation, keys }
    }

    fn mark_completed(&mut self, key: &MathCacheKey) {
        if let Some(pos) = self.keys.iter().position(|existing| existing == key) {
            self.keys.swap_remove(pos);
        }
    }
}

impl Drop for MathInFlightBatchGuard {
    fn drop(&mut self) {
        if self.keys.is_empty() {
            return;
        }

        MATH_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();

            if cache.generation != self.generation {
                return;
            }

            for key in &self.keys {
                cache.in_flight.remove(key);
            }
        });
    }
}

/// Resolves an opaque packed RGBA (`0xRRGGBBAA`) foreground color for math rendering against the
/// active theme panel surface.
pub(crate) fn pack_math_fg_rgba(fg: Hsla, theme: &Theme) -> u32 {
    let base = opaque_base(theme.bg_panel, theme.is_dark());
    let composited = composite_rgba(Rgba::from(fg), base);
    let [r, g, b, a] = rgba_bytes(composited);

    u32::from_be_bytes([r, g, b, a])
}

fn packed_rgba_hex(fg_rgba: u32) -> String {
    let [r, g, b, _] = fg_rgba.to_be_bytes();

    format!("#{r:02x}{g:02x}{b:02x}")
}

pub(crate) fn compute_math_cache_key(
    latex: &str,
    digest: ContentDigest,
    display_mode: bool,
    font_size_px: f32,
    fg_rgba: u32,
) -> MathCacheKey {
    let clamped_size = font_size_px.clamp(8.0, 72.0);
    let font_size_hundredths = (clamped_size * 100.0).round() as u32;

    MathCacheKey {
        sip_hash: digest.sip_hash,
        fnv_hash: digest.fnv_hash,
        byte_len: latex.len(),
        display_mode,
        font_size_hundredths,
        fg_rgba,
    }
}

/// Releases any retired Math GPU atlas textures through GPUI.
pub(crate) fn flush_pending_math_gpu_drops(cx: &mut App) {
    let retired = MATH_CACHE.with(|cache| cache.borrow_mut().cache.take_pending_gpu_drops());

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Clears cached math renders and releases all GPU atlas textures.
pub fn clear_math_cache(cx: &mut App) {
    let retired = MATH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        cache.clear();

        cache.cache.take_pending_gpu_drops()
    });

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

#[cfg(test)]
pub fn clear_math_cache_without_app() {
    MATH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        cache.clear();

        let _ = cache.cache.take_pending_gpu_drops();
    });
}

#[cfg(test)]
pub fn math_cache_stats() -> MathCacheStats {
    MATH_CACHE.with(|cache| {
        let state = cache.borrow();

        MathCacheStats {
            entries: state.cache.len(),
            total_gpu_bytes: state.cache.total_gpu_bytes(),
            in_flight: state.in_flight.len(),
            pending_gpu_drops: state.cache.pending_gpu_drops_len(),
        }
    })
}

/// Strictly read-only cache lookup used during `render()`. On cache miss, pushes a deduplicated
/// `MathRenderRequest` into `pending` without running TeX layout on the UI thread.
pub(crate) fn peek_or_queue_math(
    latex: &SharedString,
    digest: ContentDigest,
    display_mode: bool,
    font_size_px: f32,
    fg_rgba: u32,
    pending: &mut Vec<MathRenderRequest>,
) -> Option<MathCacheEntry> {
    if latex.len() > MAX_MATH_SOURCE_BYTES {
        return Some(MathCacheEntry::Failed(SharedString::from(format!(
            "Formula exceeds {} KiB size limit",
            MAX_MATH_SOURCE_BYTES / 1024
        ))));
    }

    let key = compute_math_cache_key(latex, digest, display_mode, font_size_px, fg_rgba);

    match MATH_CACHE.with(|cache| cache.borrow().peek_status(&key)) {
        MathPeek::Hit(entry) => return Some(entry),
        MathPeek::InFlight => return None,
        MathPeek::Miss => {}
    }

    if pending.len() < MAX_QUEUED_MATH_JOBS && !pending.iter().any(|req| req.key == key) {
        pending.push(MathRenderRequest {
            key,
            latex: latex.clone(),
            display_mode,
            font_size_px: font_size_px.clamp(8.0, 72.0),
            fg_rgba,
        });
    }

    None
}

/// Dispatches deduplicated LaTeX render jobs in bounded parallel batches on GPUI's background
/// executor, coalescing into at most one `cx.notify()` per completed batch.
pub fn dispatch_math_requests<T: 'static>(
    requests: Vec<MathRenderRequest>,
    entity: WeakEntity<T>,
    cx: &mut App,
) {
    flush_pending_math_gpu_drops(cx);

    if requests.is_empty() {
        return;
    }

    let mut to_run = Vec::new();

    let generation = MATH_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        for req in requests {
            if cache.cache.contains_key(&req.key) || cache.in_flight.contains(&req.key) {
                continue;
            }

            if cache.in_flight.len() >= MAX_QUEUED_MATH_JOBS {
                break;
            }

            cache.in_flight.insert(req.key);
            to_run.push(req);
        }

        cache.generation
    });

    if to_run.is_empty() {
        return;
    }

    let bg_executor = cx.background_executor().clone();

    let mut in_flight_guard =
        MathInFlightBatchGuard::new(generation, to_run.iter().map(|req| req.key).collect());

    cx.spawn(async move |cx| {
        let mut remaining = to_run.into_iter();

        loop {
            let mut batch_tasks = Vec::with_capacity(MAX_CONCURRENT_MATH_JOBS);

            for req in remaining.by_ref().take(MAX_CONCURRENT_MATH_JOBS) {
                batch_tasks.push(bg_executor.spawn(async move {
                    let entry = match catch_unwind(AssertUnwindSafe(|| {
                        render_math_blocking(
                            &req.latex,
                            req.display_mode,
                            req.font_size_px,
                            req.fg_rgba,
                        )
                    })) {
                        Ok(Ok(rendered)) => MathCacheEntry::Ready(rendered),
                        Ok(Err(err)) => MathCacheEntry::Failed(SharedString::from(err)),
                        Err(_) => MathCacheEntry::Failed(SharedString::new_static(
                            "Math renderer panicked",
                        )),
                    };

                    (req.key, entry)
                }));
            }

            if batch_tasks.is_empty() {
                break;
            }

            let mut finished_batch = Vec::with_capacity(batch_tasks.len());

            for task in batch_tasks {
                finished_batch.push(task.await);
            }

            let (inserted_any, retired) = MATH_CACHE.with(|cache| {
                let mut cache = cache.borrow_mut();
                let mut inserted = false;

                for (key, entry) in finished_batch {
                    in_flight_guard.mark_completed(&key);

                    let still_tracked =
                        cache.generation == generation && cache.in_flight.remove(&key);

                    if still_tracked {
                        cache.cache.insert(key, entry);

                        inserted = true;
                    } else if let Some(image) = entry.into_render_image() {
                        cache.cache.queue_gpu_drop(image);
                    }
                }

                (inserted, cache.cache.take_pending_gpu_drops())
            });

            if inserted_any || !retired.is_empty() {
                cx.update(|cx| {
                    for render_image in retired {
                        cx.drop_image(render_image, None);
                    }

                    if inserted_any {
                        let _ = entity.update(cx, |_view, cx| {
                            cx.notify();
                        });
                    }
                });
            }
        }
    })
    .detach();
}

/// Synchronously lays out and rasterizes a LaTeX formula into a 2x Retina `Arc<RenderImage>`.
pub fn render_math_blocking(
    latex: &str,
    display_mode: bool,
    font_size_px: f32,
    fg_rgba: u32,
) -> Result<RenderedMath, String> {
    let trimmed = latex.trim();

    if trimmed.is_empty() {
        return Err("Empty LaTeX formula".to_string());
    }

    if trimmed.len() > MAX_MATH_SOURCE_BYTES {
        return Err(format!(
            "Formula exceeds {} KiB size limit",
            MAX_MATH_SOURCE_BYTES / 1024
        ));
    }

    let font_size = font_size_px.clamp(8.0, 72.0);

    let layout = katex_native::layout(katex_context(), trimmed, display_mode)
        .map_err(|err| err.to_string())?;

    let px_per_em = f64::from(font_size) * f64::from(MATH_RASTER_SCALE);
    let fg_hex = packed_rgba_hex(fg_rgba);
    let svg_str = katex_svg::to_svg(&layout, px_per_em, &fg_hex);

    let tree = usvg::Tree::from_str(&svg_str, math_svg_options())
        .map_err(|err| format!("Math SVG parse failed: {err}"))?;

    let size = tree.size().to_int_size();
    let dev_w = size.width();
    let dev_h = size.height();

    if dev_w == 0 || dev_h == 0 {
        return Err("Formula rendered to empty bounds".to_string());
    }

    if dev_w > MAX_MATH_RASTER_EDGE_PX
        || dev_h > MAX_MATH_RASTER_EDGE_PX
        || u64::from(dev_w).saturating_mul(u64::from(dev_h)) > MAX_MATH_RASTER_PIXELS
    {
        return Err(format!(
            "Formula dimensions ({dev_w}x{dev_h}) exceed raster limit"
        ));
    }

    let mut pixmap = tiny_skia::Pixmap::new(dev_w, dev_h)
        .ok_or_else(|| "Failed to allocate math raster buffer".to_string())?;

    resvg::render(&tree, tiny_skia::Transform::default(), &mut pixmap.as_mut());

    // GPUI `RenderImage` expects straight (non-premultiplied) BGRA pixels inside `RgbaImage`.
    let pixel_count = (dev_w as usize).saturating_mul(dev_h as usize);

    let mut bgra_bytes = Vec::with_capacity(pixel_count.saturating_mul(4));

    for pixel in pixmap.pixels() {
        let straight = pixel.demultiply();

        bgra_bytes.push(straight.blue());
        bgra_bytes.push(straight.green());
        bgra_bytes.push(straight.red());
        bgra_bytes.push(straight.alpha());
    }

    let gpu_bytes = bgra_bytes.len();

    let image_buf = RgbaImage::from_raw(dev_w, dev_h, bgra_bytes)
        .ok_or_else(|| "Invalid math raster buffer dimensions".to_string())?;

    let render_image = Arc::new(RenderImage::new(SmallVec::from_elem(
        Frame::new(image_buf),
        1,
    )));

    let metrics = MathMetrics {
        width_px: ((dev_w as f32) / MATH_RASTER_SCALE).max(1.0),
        height_px: ((dev_h as f32) / MATH_RASTER_SCALE).max(1.0),
        baseline_px: (layout.height as f32 * font_size).max(0.0),
        depth_px: (layout.depth as f32 * font_size).max(0.0),
    };

    Ok(RenderedMath {
        render_image,
        metrics,
        gpu_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_DARK_FG: u32 = 0xe6e6_e6ff;
    const TEST_LIGHT_FG: u32 = 0x1a1a_1aff;

    #[test]
    fn renders_common_display_and_inline_formulas_and_handles_invalid_syntax() {
        let display = render_math_blocking(
            r"\sum_{i=1}^{n} i^2 = \frac{n(n+1)(2n+1)}{6}",
            true,
            16.0,
            TEST_DARK_FG,
        )
        .expect("display summation formula should render");

        assert!(display.metrics.width_px > 20.0);
        assert!(display.metrics.height_px > 16.0);
        assert!(display.metrics.baseline_px > 0.0);
        assert!(display.gpu_bytes > 0);

        let bytes = display
            .render_image
            .as_bytes(0)
            .expect("rendered frame bytes");

        assert!(
            bytes.as_chunks::<4>().0.iter().any(|px| px[3] > 200),
            "rasterized formula must contain visible glyphs"
        );

        let inline = render_math_blocking(r"E = mc^2", false, 14.0, TEST_LIGHT_FG)
            .expect("inline formula should render");

        assert!(inline.metrics.width_px > 10.0);
        assert!(inline.metrics.height_px < display.metrics.height_px);

        let matrix = render_math_blocking(
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            true,
            16.0,
            TEST_DARK_FG,
        )
        .expect("matrix environment should render");

        assert!(matrix.metrics.height_px > 20.0);

        let invalid = render_math_blocking(r"\frac{1}{", true, 16.0, TEST_DARK_FG);

        assert!(invalid.is_err(), "unclosed brace should return parse error");
    }

    #[test]
    fn renders_cjk_text_inside_formula_and_isolates_cache_keys_by_style() {
        let cjk = render_math_blocking(r"\text{能量 } E = mc^2", true, 16.0, TEST_LIGHT_FG)
            .expect("formula with CJK \\text should render");

        assert!(cjk.metrics.width_px > 30.0);

        let digest = ContentDigest::of_str("x^2");
        let k_display = compute_math_cache_key("x^2", digest, true, 15.0, TEST_DARK_FG);
        let k_inline = compute_math_cache_key("x^2", digest, false, 15.0, TEST_DARK_FG);
        let k_light = compute_math_cache_key("x^2", digest, true, 15.0, TEST_LIGHT_FG);
        let k_large = compute_math_cache_key("x^2", digest, true, 18.0, TEST_DARK_FG);

        assert_ne!(k_display, k_inline);
        assert_ne!(k_display, k_light);
        assert_ne!(k_display, k_large);
    }

    #[test]
    fn peek_or_queue_deduplicates_and_clear_resets_cache() {
        clear_math_cache_without_app();

        let latex = SharedString::new_static(r"\alpha + \beta");
        let digest = ContentDigest::of_str(&latex);

        let mut pending = Vec::new();

        assert!(
            peek_or_queue_math(&latex, digest, true, 15.0, TEST_DARK_FG, &mut pending).is_none()
        );
        assert!(
            peek_or_queue_math(&latex, digest, true, 15.0, TEST_DARK_FG, &mut pending).is_none()
        );
        assert_eq!(
            pending.len(),
            1,
            "identical formula requests in one frame must deduplicate"
        );

        let stats = math_cache_stats();

        assert_eq!(stats.entries, 0);
        assert_eq!(stats.in_flight, 0);
    }
}
