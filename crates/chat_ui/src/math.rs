//! Pure-Rust LaTeX math rendering powered by `katex-native` (`katex-rs`) and workspace `resvg`.
//!
//! All TeX parsing, KaTeX layout, and 2x Retina SVG rasterization execute on GPUI's background
//! executor. Render passes perform lock-free thread-local cache lookups (`BoundedGpuCache::get_lru`)
//! with zero `Mutex`/`RwLock` contention. Completed batches coalesce into at most one `cx.notify()`
//! per batch, off-screen bitmaps are evicted via `ViewportPinTable`, and retired `Arc<RenderImage>`
//! handles are released via `cx.drop_image(...)` to keep GPU sprite atlas memory bounded.

use std::cell::RefCell;
use std::fmt;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    App, BackgroundExecutor, EntityId, Hsla, RenderImage, Rgba, SharedString, Task, WeakEntity,
};
use image::RgbaImage;
use katex_native::katex::KatexContext;
use katex_native::{FONTS as KATEX_FONTS, svg as katex_svg};
use nmd_ui::{BoundedLru, Theme};
use resvg::tiny_skia;
use resvg::usvg::{self, fontdb};

use crate::cache_util::{
    AssetPeek, ContentDigest, GpuAssetCacheState, GpuCacheEntry, IdleEngineStore, IdleEngineUnload,
    ViewportPinTable, bgra_frame_to_render_image, clear_gpu_cache, composite_rgba,
    dispatch_gpu_asset_batch_with_hook, drop_retired_gpu_images, flush_gpu_drops, opaque_base,
    push_unique_pending, record_rendered_math_pin, rgba_bytes,
};

pub const MAX_MATH_SOURCE_BYTES: usize = 16 * 1024;
pub const MAX_MATH_CACHE_ENTRIES: usize = 512;
pub const MAX_MATH_CACHE_BYTES: usize = 12 * 1024 * 1024;
pub const MAX_MATH_METRICS_CACHE_ENTRIES: usize = 256;
pub const MAX_QUEUED_MATH_JOBS: usize = 128;
pub const MAX_CONCURRENT_MATH_JOBS: usize = 4;
pub const MATH_ENGINE_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

const MATH_RASTER_SCALE: f32 = 2.0;
const MAX_MATH_RASTER_EDGE_PX: u32 = 4096;
const MAX_MATH_RASTER_PIXELS: u64 = 8_000_000;
const MATH_ENGINE_RETRY_FLOOR: Duration = Duration::from_millis(50);

struct MathEngine {
    katex: KatexContext,
    base_svg_options: usvg::Options<'static>,
    system_svg_options: OnceLock<usvg::Options<'static>>,
}

impl MathEngine {
    fn load() -> Self {
        Self {
            katex: KatexContext::default(),
            base_svg_options: build_math_svg_options(false),
            system_svg_options: OnceLock::new(),
        }
    }

    fn svg_options(&self, needs_system_fonts: bool) -> &usvg::Options<'static> {
        if needs_system_fonts {
            self.system_svg_options
                .get_or_init(|| build_math_svg_options(true))
        } else {
            &self.base_svg_options
        }
    }
}

fn build_math_svg_options(load_system_fonts: bool) -> usvg::Options<'static> {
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

    if load_system_fonts {
        // Load system fonts only when a formula contains non-ASCII glyphs such as CJK `\text{...}`.
        db.load_system_fonts();
    }

    usvg::Options {
        fontdb: Arc::new(db),
        ..usvg::Options::default()
    }
}

type MathEngineStore = IdleEngineStore<MathEngine>;

static MATH_ENGINE_STORE: MathEngineStore = MathEngineStore::new();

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

type MathCacheState = GpuAssetCacheState<MathCacheKey, MathCacheEntry>;

thread_local! {
    static MATH_CACHE: RefCell<MathCacheState> = RefCell::new(
        GpuAssetCacheState::new(MAX_MATH_CACHE_ENTRIES, MAX_MATH_CACHE_BYTES)
    );
    static MATH_PINS: RefCell<ViewportPinTable<MathCacheKey>> = RefCell::new(ViewportPinTable::new());
    static MATH_METRICS_CACHE: RefCell<BoundedLru<MathCacheKey, MathMetrics>> =
        RefCell::new(BoundedLru::new(MAX_MATH_METRICS_CACHE_ENTRIES));
    static MATH_IDLE_UNLOAD_TASK: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
}

async fn run_idle_math_engine_unload_loop(timer_bg: BackgroundExecutor) {
    let mut wait = MATH_ENGINE_IDLE_TIMEOUT;

    loop {
        timer_bg.timer(wait).await;

        match MATH_ENGINE_STORE.unload_if_idle(Instant::now(), MATH_ENGINE_IDLE_TIMEOUT) {
            IdleEngineUnload::Empty => break,
            IdleEngineUnload::Unloaded(evicted) => {
                drop(evicted);
                break;
            }
            IdleEngineUnload::Active(remaining) => {
                wait = remaining.max(MATH_ENGINE_RETRY_FLOOR);
            }
        }
    }
}

fn schedule_math_engine_idle_unload(cx: &App) {
    let bg = cx.background_executor().clone();
    let timer_bg = bg.clone();
    let task = bg.spawn(run_idle_math_engine_unload_loop(timer_bg));

    MATH_IDLE_UNLOAD_TASK.with(|slot| {
        *slot.borrow_mut() = Some(task);
    });
}

pub(crate) fn update_math_row_pins(owner: EntityId, row_ix: usize, keys: &[MathCacheKey]) -> bool {
    MATH_PINS.with(|pins| {
        pins.borrow_mut().update_row(owner, row_ix, keys, |key| {
            MATH_CACHE.with(|cache| cache.borrow_mut().cache.touch(key));
        })
    })
}

pub(crate) fn prune_math_pins_outside_range(owner: EntityId, keep_range: Range<usize>) -> bool {
    MATH_PINS.with(|pins| {
        pins.borrow_mut()
            .prune_owner_outside_range(owner, keep_range, |key| {
                MATH_CACHE.with(|cache| cache.borrow_mut().cache.touch(key));
            })
    })
}

pub(crate) fn release_math_owner_pins(owner: EntityId) -> bool {
    MATH_PINS.with(|pins| {
        pins.borrow_mut().release_owner(owner, |key| {
            MATH_CACHE.with(|cache| cache.borrow_mut().cache.touch(key));
        })
    })
}

pub(crate) fn has_cached_math() -> bool {
    MATH_CACHE.with(|cache| !cache.borrow().cache.is_empty())
}

pub(crate) fn evict_offscreen_math(
    now: Instant,
    max_age: Duration,
    cx: &mut App,
) -> Option<Duration> {
    let (retired, next_retry) = MATH_PINS.with(|pins| {
        let pins = pins.borrow();

        MATH_CACHE.with(|cache| {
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

/// Returns previously measured layout metrics for an evicted block formula so placeholders keep
/// a steady height while the formula re-rasterizes off the UI thread.
pub(crate) fn peek_math_metrics(
    latex: &str,
    digest: ContentDigest,
    display_mode: bool,
    font_size_px: f32,
    fg_rgba: u32,
) -> Option<MathMetrics> {
    let key = compute_math_cache_key(latex, digest, display_mode, font_size_px, fg_rgba);
    MATH_METRICS_CACHE.with(|metrics| metrics.borrow().peek(&key).copied())
}

/// Resolves an opaque packed RGBA (`0xRRGGBBAA`) foreground color for math rendering against the
/// active theme panel surface.
pub(crate) fn pack_math_fg_rgba(fg: Hsla, theme: &Theme) -> u32 {
    let base = opaque_base(theme.bg_panel, theme.is_dark());
    let composited = composite_rgba(Rgba::from(fg), base);
    u32::from_be_bytes(rgba_bytes(composited))
}

pub(crate) fn compute_math_cache_key(
    latex: &str,
    digest: ContentDigest,
    display_mode: bool,
    font_size_px: f32,
    fg_rgba: u32,
) -> MathCacheKey {
    MathCacheKey {
        sip_hash: digest.sip_hash,
        fnv_hash: digest.fnv_hash,
        byte_len: latex.len(),
        display_mode,
        font_size_hundredths: (font_size_px.clamp(8.0, 72.0) * 100.0).round() as u32,
        fg_rgba,
    }
}

/// Releases any retired Math GPU atlas textures through GPUI.
pub(crate) fn flush_pending_math_gpu_drops(cx: &mut App) {
    flush_gpu_drops(&MATH_CACHE, cx);
}

/// Clears cached math renders and releases all GPU atlas textures.
pub fn clear_math_cache(cx: &mut App) {
    MATH_PINS.with(|pins| pins.borrow_mut().clear());
    MATH_METRICS_CACHE.with(|metrics| {
        let _ = metrics.borrow_mut().clear();
    });
    clear_gpu_cache(&MATH_CACHE, cx);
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
    record_rendered_math_pin(key);

    match MATH_CACHE.with(|cache| cache.borrow_mut().peek_status_lru(&key)) {
        AssetPeek::Hit(entry) => return Some(entry),
        AssetPeek::InFlight => return None,
        AssetPeek::Miss => {}
    }

    push_unique_pending(
        pending,
        Some(MAX_QUEUED_MATH_JOBS),
        key,
        |req| req.key,
        || MathRenderRequest {
            key,
            latex: latex.clone(),
            display_mode,
            font_size_px: font_size_px.clamp(8.0, 72.0),
            fg_rgba,
        },
    );

    None
}

/// Dispatches deduplicated LaTeX render jobs in bounded parallel batches on GPUI's background
/// executor, coalescing into at most one `cx.notify()` per completed batch.
pub fn dispatch_math_requests<T: 'static>(
    requests: Vec<MathRenderRequest>,
    entity: WeakEntity<T>,
    cx: &mut App,
) {
    let dispatched = dispatch_gpu_asset_batch_with_hook(
        &MATH_CACHE,
        requests,
        MAX_QUEUED_MATH_JOBS,
        MAX_CONCURRENT_MATH_JOBS,
        entity,
        cx,
        |req| req.key,
        || ((), ()),
        |req, ()| {
            let entry = match catch_unwind(AssertUnwindSafe(|| {
                render_math_blocking(&req.latex, req.display_mode, req.font_size_px, req.fg_rgba)
            })) {
                Ok(Ok(rendered)) => MathCacheEntry::Ready(rendered),
                Ok(Err(err)) => MathCacheEntry::Failed(SharedString::from(err)),
                Err(_) => {
                    MathCacheEntry::Failed(SharedString::new_static("Math renderer panicked"))
                }
            };

            (req.key, entry)
        },
        |key, entry| {
            if let MathCacheEntry::Ready(rendered) = entry {
                MATH_METRICS_CACHE.with(|metrics| {
                    let _ = metrics.borrow_mut().insert(*key, rendered.metrics, 0);
                });
            }

            MATH_PINS.with(|pins| !pins.borrow().is_pinned(key))
        },
    );

    if dispatched {
        schedule_math_engine_idle_unload(cx);
    }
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
    let lease = MATH_ENGINE_STORE.acquire(MathEngine::load);
    let engine = lease.engine();
    let layout = katex_native::layout(&engine.katex, trimmed, display_mode)
        .map_err(|err| err.to_string())?;
    let px_per_em = f64::from(font_size) * f64::from(MATH_RASTER_SCALE);
    let [r, g, b, _] = fg_rgba.to_be_bytes();
    let svg_str = katex_svg::to_svg(&layout, px_per_em, &format!("#{r:02x}{g:02x}{b:02x}"));
    let needs_system_fonts = !trimmed.is_ascii();
    let tree = usvg::Tree::from_str(&svg_str, engine.svg_options(needs_system_fonts))
        .map_err(|err| format!("Math SVG parse failed: {err}"))?;
    let size = tree.size().to_int_size();
    let (dev_w, dev_h) = (size.width(), size.height());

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

        bgra_bytes.extend_from_slice(&[
            straight.blue(),
            straight.green(),
            straight.red(),
            straight.alpha(),
        ]);
    }

    let gpu_bytes = bgra_bytes.len();
    let image_buf = RgbaImage::from_raw(dev_w, dev_h, bgra_bytes)
        .ok_or_else(|| "Invalid math raster buffer dimensions".to_string())?;

    Ok(RenderedMath {
        render_image: bgra_frame_to_render_image(image_buf),
        metrics: MathMetrics {
            width_px: ((dev_w as f32) / MATH_RASTER_SCALE).max(1.0),
            height_px: ((dev_h as f32) / MATH_RASTER_SCALE).max(1.0),
            baseline_px: (layout.height as f32 * font_size).max(0.0),
            depth_px: (layout.depth as f32 * font_size).max(0.0),
        },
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
        assert!(
            render_math_blocking(r"\frac{1}{", true, 16.0, TEST_DARK_FG).is_err(),
            "unclosed brace should return parse error"
        );
    }

    #[test]
    fn ascii_formulas_skip_system_fonts_and_idle_engine_unloads() {
        let store = MathEngineStore::new();
        assert!(!store.is_loaded());

        {
            let lease = store.acquire(MathEngine::load);
            let _ = lease.engine().svg_options(false);
            assert!(store.is_loaded());
            assert!(
                !store
                    .inspect_loaded(|engine| engine.system_svg_options.get().is_some())
                    .unwrap_or(false)
            );
            assert!(matches!(
                store.unload_if_idle(Instant::now(), Duration::ZERO),
                IdleEngineUnload::Active(_)
            ));
        }

        assert!(matches!(
            store.unload_if_idle(Instant::now(), Duration::from_secs(60)),
            IdleEngineUnload::Active(_)
        ));
        assert!(store.is_loaded());

        let evicted = store.unload_if_idle(
            Instant::now() + Duration::from_secs(120),
            Duration::from_secs(90),
        );
        assert!(matches!(evicted, IdleEngineUnload::Unloaded(_)));
        assert!(!store.is_loaded());
        assert!(matches!(
            store.unload_if_idle(Instant::now(), Duration::ZERO),
            IdleEngineUnload::Empty
        ));
    }
}
