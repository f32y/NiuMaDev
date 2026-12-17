//! Full-color `vscode-icons` file & folder icon widget backed by [`BoundedGpuCache`] and
//! frame-coalesced background rasterization.
//!
//! Upstream SVGs are stored verbatim in `nmd_file_icons` and rasterized off the UI thread at a
//! bounded `64×64` Retina resolution via [`gpui::SvgRenderer::render_parsed`]. Missing icons
//! requested during a render pass are deduplicated and flushed in a single deferred batch so all
//! newly rasterized icons coalesce into **at most one** `cx.notify()` per waiting view, while
//! retired `Arc<RenderImage>` handles are released via `cx.drop_image(...)`.

pub use nmd_file_icons::{FileIconId, SvgIconId};

use std::cell::RefCell;
use std::mem;
use std::sync::Arc;

use gpui::{
    AnyElement, App, DevicePixels, EntityId, IntoElement, ObjectFit, Pixels, RenderImage,
    RenderOnce, Styled, StyledImage, SvgRenderer, SvgSize, Window, div, img, px, size,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::assets::IconName;
use crate::cache::{BoundedGpuCache, GpuCacheEntry};
use crate::icon::Icon;
use crate::theme::ActiveTheme;

/// Target device-pixel edge length for cached file icon rasterization (crisp up to 4× HiDPI
/// at 16px logical display size while capping each cached sprite at ~16 KiB).
const FILE_ICON_RASTER_PX: i32 = 64;

/// Maximum number of rasterized file icons retained in GPU memory (~8 MiB at 16 KiB/icon).
const MAX_FILE_ICON_CACHE_ENTRIES: usize = 512;

const MAX_FILE_ICON_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone)]
enum FileIconCacheEntry {
    Ready {
        render_image: Arc<RenderImage>,
        gpu_bytes: usize,
    },
    Failed,
}

impl GpuCacheEntry for FileIconCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize {
        match self {
            Self::Ready { gpu_bytes, .. } => *gpu_bytes,
            Self::Failed => 0,
        }
    }

    fn into_render_image(self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready { render_image, .. } => Some(render_image),
            Self::Failed => None,
        }
    }
}

struct FileIconCacheState {
    cache: BoundedGpuCache<SvgIconId, FileIconCacheEntry>,
    in_flight: FxHashSet<SvgIconId>,
    pending_batch: Vec<SvgIconId>,
    waiting_views: FxHashMap<SvgIconId, FxHashSet<EntityId>>,
    flush_scheduled: bool,
    generation: u64,
}

impl FileIconCacheState {
    fn new() -> Self {
        Self {
            cache: BoundedGpuCache::new(MAX_FILE_ICON_CACHE_ENTRIES, MAX_FILE_ICON_CACHE_BYTES),
            in_flight: FxHashSet::default(),
            pending_batch: Vec::new(),
            waiting_views: FxHashMap::default(),
            flush_scheduled: false,
            generation: 0,
        }
    }
}

thread_local! {
    static FILE_ICON_CACHE: RefCell<FileIconCacheState> = RefCell::new(FileIconCacheState::new());
}

/// Clears the bounded file-icon GPU sprite cache and releases retired textures via `cx.drop_image`.
pub fn clear_file_icon_cache(cx: &mut App) {
    let drops = FILE_ICON_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();

        state.generation = state.generation.wrapping_add(1);

        state.cache.clear();
        state.in_flight.clear();
        state.pending_batch.clear();
        state.waiting_views.clear();

        state.flush_scheduled = false;

        state.cache.take_pending_gpu_drops()
    });

    for render_image in drops {
        cx.drop_image(render_image, None);
    }
}

fn peek_or_enqueue_file_icon(
    svg_id: SvgIconId,
    view_id: EntityId,
    cx: &mut App,
) -> Option<FileIconCacheEntry> {
    let mut should_schedule = false;

    let cached = FILE_ICON_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();

        if let Some(entry) = state.cache.peek(&svg_id) {
            return Some(entry);
        }

        state
            .waiting_views
            .entry(svg_id)
            .or_default()
            .insert(view_id);

        if state.in_flight.insert(svg_id) {
            state.pending_batch.push(svg_id);

            if !state.flush_scheduled {
                state.flush_scheduled = true;
                should_schedule = true;
            }
        }

        None
    });

    if should_schedule {
        cx.defer(flush_pending_file_icons);
    }

    cached
}

fn flush_pending_file_icons(cx: &mut App) {
    let (batch, batch_gen, drops) = FILE_ICON_CACHE.with(|cell| {
        let mut state = cell.borrow_mut();

        state.flush_scheduled = false;

        let batch = mem::take(&mut state.pending_batch);
        let drops = state.cache.take_pending_gpu_drops();

        (batch, state.generation, drops)
    });

    for render_image in drops {
        cx.drop_image(render_image, None);
    }

    if batch.is_empty() {
        return;
    }

    let svg_renderer = cx.svg_renderer();

    let bg_task = cx
        .background_executor()
        .spawn(async move { rasterize_icon_batch(&batch, &svg_renderer) });

    cx.spawn(async move |cx| {
        let rendered = bg_task.await;

        cx.update(|cx| {
            let mut stale_drops: Vec<Arc<RenderImage>> = Vec::new();
            let mut evicted_drops: Vec<Arc<RenderImage>> = Vec::new();
            let mut views_to_notify: FxHashSet<EntityId> = FxHashSet::default();

            FILE_ICON_CACHE.with(|cell| {
                let mut state = cell.borrow_mut();

                if state.generation != batch_gen {
                    for (_, entry) in rendered {
                        if let Some(image) = entry.into_render_image() {
                            stale_drops.push(image);
                        }
                    }

                    return;
                }

                for (svg_id, entry) in rendered {
                    state.in_flight.remove(&svg_id);
                    state.cache.insert(svg_id, entry);

                    if let Some(waiters) = state.waiting_views.remove(&svg_id) {
                        views_to_notify.extend(waiters);
                    }
                }

                evicted_drops = state.cache.take_pending_gpu_drops();
            });

            for render_image in stale_drops.into_iter().chain(evicted_drops) {
                cx.drop_image(render_image, None);
            }

            for view_id in views_to_notify {
                cx.notify(view_id);
            }
        });
    })
    .detach();
}

fn rasterize_icon_batch(
    batch: &[SvgIconId],
    svg_renderer: &SvgRenderer,
) -> Vec<(SvgIconId, FileIconCacheEntry)> {
    let target_size = SvgSize::Size(size(
        DevicePixels(FILE_ICON_RASTER_PX),
        DevicePixels(FILE_ICON_RASTER_PX),
    ));

    let mut out = Vec::with_capacity(batch.len());

    for &svg_id in batch {
        let entry = rasterize_single_icon(svg_id, svg_renderer, target_size);

        out.push((svg_id, entry));
    }

    out
}

fn rasterize_single_icon(
    svg_id: SvgIconId,
    svg_renderer: &SvgRenderer,
    target_size: SvgSize,
) -> FileIconCacheEntry {
    let bytes = svg_id.load_svg_bytes();

    if bytes.is_empty() {
        return FileIconCacheEntry::Failed;
    }

    let Ok(parsed) = svg_renderer.parse_svg(&bytes) else {
        return FileIconCacheEntry::Failed;
    };

    let Ok(render_image) = svg_renderer.render_parsed(&parsed, target_size) else {
        return FileIconCacheEntry::Failed;
    };

    let dev_size = render_image.size(0);
    let dev_w = u32::try_from(i32::from(dev_size.width)).unwrap_or(1).max(1) as usize;

    let dev_h = u32::try_from(i32::from(dev_size.height))
        .unwrap_or(1)
        .max(1) as usize;

    let gpu_bytes = dev_w.saturating_mul(dev_h).saturating_mul(4);

    FileIconCacheEntry::Ready {
        render_image,
        gpu_bytes,
    }
}

/// Full-color file or folder icon from the embedded `vscode-icons` catalog.
///
/// Automatically selects the light-theme variant when `!cx.theme().is_dark()` and shares a
/// single cached GPU sprite across themes when no distinct light variant exists.
#[derive(IntoElement)]
pub struct FileIcon {
    icon: FileIconId,
    size: Pixels,
    opacity: Option<f32>,
}

impl FileIcon {
    pub fn new(icon: FileIconId) -> Self {
        Self {
            icon,
            size: px(14.0),
            opacity: None,
        }
    }

    pub fn from_file_path(path: &str) -> Self {
        Self::new(FileIconId::from_file_path(path))
    }

    pub fn from_folder_path(path: &str, is_open: bool) -> Self {
        Self::new(FileIconId::from_folder_path(path, is_open))
    }

    pub fn from_path(path: &str, is_dir: bool, is_open: bool) -> Self {
        Self::new(FileIconId::from_path(path, is_dir, is_open))
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;

        self
    }

    pub fn opacity(mut self, opacity: f32) -> Self {
        self.opacity = Some(opacity);

        self
    }
}

impl RenderOnce for FileIcon {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_light = !cx.theme().is_dark();
        let svg_id = self.icon.svg_id(is_light);

        match peek_or_enqueue_file_icon(svg_id, window.current_view(), cx) {
            Some(FileIconCacheEntry::Ready { render_image, .. }) => {
                let mut el = img(render_image)
                    .size(self.size)
                    .flex_shrink_0()
                    .object_fit(ObjectFit::Contain);

                if let Some(alpha) = self.opacity {
                    el = el.opacity(alpha);
                }

                el.into_any_element()
            }
            None => div().size(self.size).flex_shrink_0().into_any_element(),
            Some(FileIconCacheEntry::Failed) => {
                render_fallback_icon(self.icon, self.size, self.opacity, cx)
            }
        }
    }
}

fn render_fallback_icon(
    icon: FileIconId,
    size: Pixels,
    opacity: Option<f32>,
    cx: &App,
) -> AnyElement {
    let fallback = if icon.is_folder() {
        IconName::Folder
    } else {
        IconName::FileText
    };

    let color = match opacity {
        Some(alpha) => cx.theme().fg_muted.opacity(alpha),
        None => cx.theme().fg_muted,
    };

    Icon::new(fallback)
        .size(size)
        .color(color)
        .into_any_element()
}
