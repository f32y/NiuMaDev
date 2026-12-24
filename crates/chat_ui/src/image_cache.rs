//! Asynchronous, bounded-memory image loading and decoding cache for transcript thumbnails,
//! inline message images, and full-resolution lightbox previews.
//!
//! All disk reads, decompression-bomb dimension checks, EXIF orientation fixes, Retina
//! downsampling, and RGBA-to-BGRA conversions run on GPUI's background executor. Render passes
//! perform strictly read-only cache peeks. Whenever entries are evicted or cleared, retired
//! `Arc<RenderImage>` handles are queued and dropped via `cx.drop_image(...)` so Metal sprite
//! atlas textures never leak.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use std::{env, fs, mem};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE as BASE64_URL_SAFE};
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, FontWeight, Image as GpuiImage,
    ImageFormat as GpuiImageFormat, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ObjectFit, ParentElement, Pixels, Point, RenderImage, SharedString, StatefulInteractiveElement,
    Styled, StyledImage, SvgRenderer, WeakEntity, Window, div, img, px,
};
use image::imageops::{FilterType, resize};
use image::{DynamicImage, Frame, ImageDecoder, ImageFormat, ImageReader};
use nmd_base::id::BlobId;
use nmd_base::path::{
    is_network_or_device_path, is_windows_drive_path, parse_file_uri_to_local_path,
    percent_decode_bytes, starts_with_ignore_ascii_case, strip_windows_drive_leading_slash,
};
use nmd_base::utils::looks_like_svg;
use nmd_i18n::tr;
use nmd_protocol::chat::BlobRef;
use nmd_ui::{ActiveTheme, DotPulseSpinner, Icon, IconName, tooltip_text};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::cache_util::{
    BoundedGpuCache, ContentDigest, FNV_OFFSET_BASIS, GpuCacheEntry, TwoGenCache, fnv_mix,
};

pub const MAX_IMAGE_CACHE_ENTRIES: usize = 64;
pub const MAX_IMAGE_CACHE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_QUEUED_IMAGE_DECODES: usize = 32;
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;
const KNOWN_DIMENSIONS_GEN_LIMIT: usize = 512;
pub const MAX_IMAGE_EDGE_PX: u32 = 8192;
pub const MAX_IMAGE_TOTAL_PIXELS: u64 = 36_000_000;
pub const MAX_LOCAL_IMAGE_FILE_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_REMOTE_IMAGE_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub const THUMBNAIL_MAX_EDGE_PX: u32 = 512;
pub const INLINE_MAX_EDGE_PX: u32 = 1440;
pub const FULL_LIGHTBOX_MAX_EDGE_PX: u32 = 4096;

/// Identifies the origin of an image displayed in the chat transcript or lightbox.
#[derive(Clone, Debug)]
pub enum ImageSourceRef {
    Blob {
        blob_id: BlobId,
        media_type: SharedString,
        byte_length: u64,
    },
    LocalFile {
        path: SharedString,
    },
    DataUri {
        uri: SharedString,
        digest: ContentDigest,
    },
    RemoteUrl {
        url: SharedString,
    },
}

impl PartialEq for ImageSourceRef {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Blob {
                    blob_id: a_id,
                    media_type: a_mt,
                    byte_length: a_len,
                },
                Self::Blob {
                    blob_id: b_id,
                    media_type: b_mt,
                    byte_length: b_len,
                },
            ) => a_id == b_id && a_mt == b_mt && a_len == b_len,
            (Self::LocalFile { path: a }, Self::LocalFile { path: b }) => a == b,
            (
                Self::DataUri {
                    uri: a_uri,
                    digest: a_digest,
                },
                Self::DataUri {
                    uri: b_uri,
                    digest: b_digest,
                },
            ) => a_digest == b_digest && a_uri.len() == b_uri.len(),
            (Self::RemoteUrl { url: a }, Self::RemoteUrl { url: b }) => a == b,
            _ => false,
        }
    }
}

impl Eq for ImageSourceRef {}

impl Hash for ImageSourceRef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        mem::discriminant(self).hash(state);

        match self {
            Self::Blob {
                blob_id,
                media_type,
                byte_length,
            } => {
                blob_id.hash(state);
                media_type.hash(state);
                byte_length.hash(state);
            }
            Self::LocalFile { path } => path.hash(state),
            Self::DataUri { uri, digest } => {
                digest.hash(state);
                uri.len().hash(state);
            }
            Self::RemoteUrl { url } => url.hash(state),
        }
    }
}

impl ImageSourceRef {
    pub fn from_blob_ref(blob: &BlobRef) -> Self {
        Self::Blob {
            blob_id: blob.blob_id.clone(),
            media_type: SharedString::from(blob.media_type.clone()),
            byte_length: blob.byte_length,
        }
    }

    pub fn data_uri(uri: impl Into<SharedString>) -> Self {
        let uri = uri.into();
        let digest = ContentDigest::of_str(uri.as_ref());

        Self::DataUri { uri, digest }
    }

    pub(crate) fn data_uri_with_digest(uri: SharedString, digest: Option<ContentDigest>) -> Self {
        let digest = digest.unwrap_or_else(|| ContentDigest::of_str(uri.as_ref()));

        Self::DataUri { uri, digest }
    }

    pub fn display_label(&self) -> SharedString {
        match self {
            Self::Blob {
                blob_id,
                media_type,
                ..
            } => {
                let ext = extension_from_media_type(media_type);
                let short_id: String = blob_id.as_str().chars().take(8).collect();

                SharedString::from(format!("image-{short_id}.{ext}"))
            }
            Self::LocalFile { path } => Path::new(path.as_ref())
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| SharedString::from(name.to_string()))
                .unwrap_or_else(|| path.clone()),
            Self::DataUri { .. } => SharedString::from("embedded-image"),
            Self::RemoteUrl { url } => {
                let stripped = strip_query_and_fragment(url.as_ref());

                stripped
                    .rsplit('/')
                    .find(|segment| !segment.is_empty())
                    .map(|name| SharedString::from(name.to_string()))
                    .unwrap_or_else(|| url.clone())
            }
        }
    }
}

/// Resolution tier used to bound GPU texture memory based on display surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageLoadTier {
    Thumbnail,
    Inline,
    Full,
}

impl ImageLoadTier {
    pub const fn max_edge_px(self) -> u32 {
        match self {
            Self::Thumbnail => THUMBNAIL_MAX_EDGE_PX,
            Self::Inline => INLINE_MAX_EDGE_PX,
            Self::Full => FULL_LIGHTBOX_MAX_EDGE_PX,
        }
    }
}

/// One entry in a lightbox gallery opened from the transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageGalleryItem {
    pub source: ImageSourceRef,
    pub label: SharedString,
    pub alt: Option<SharedString>,
    pub authored_width_px: Option<u32>,
    pub authored_height_px: Option<u32>,
}

impl ImageGalleryItem {
    pub fn from_blob_ref(blob: &BlobRef) -> Self {
        let source = ImageSourceRef::from_blob_ref(blob);
        let label = source.display_label();

        Self {
            source,
            label,
            alt: None,
            authored_width_px: None,
            authored_height_px: None,
        }
    }

    pub fn from_source(source: ImageSourceRef, alt: Option<SharedString>) -> Self {
        let label = alt
            .as_ref()
            .filter(|text| !text.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| source.display_label());

        Self {
            source,
            label,
            alt,
            authored_width_px: None,
            authored_height_px: None,
        }
    }

    pub fn with_authored_size(mut self, width_px: Option<u32>, height_px: Option<u32>) -> Self {
        self.authored_width_px = width_px.filter(|&w| w > 0);
        self.authored_height_px = height_px.filter(|&h| h > 0);

        self
    }
}

/// Lightweight metadata fingerprint for a local image file used to detect on-disk rewrites
/// without re-reading or re-decoding unchanged files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalFileStamp {
    pub len: u64,
    pub modified_nanos: u128,
}

/// Builds a [`LocalFileStamp`] from already-queried filesystem metadata for a regular file.
pub fn local_file_stamp_from_metadata(meta: &fs::Metadata) -> Option<LocalFileStamp> {
    if !meta.is_file() {
        return None;
    }

    let modified_nanos = meta
        .modified()
        .ok()
        .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |dur| dur.as_nanos());

    Some(LocalFileStamp {
        len: meta.len(),
        modified_nanos,
    })
}

/// Reads the `(len, modified_nanos)` fingerprint of a regular local file without opening its bytes.
pub fn probe_local_file_stamp(path: &Path) -> Option<LocalFileStamp> {
    let meta = fs::metadata(path).ok()?;

    local_file_stamp_from_metadata(&meta)
}

fn probe_local_file_stamp_str(path: &str) -> Option<LocalFileStamp> {
    let trimmed = path.trim();

    if trimmed.is_empty()
        || trimmed.starts_with("~/")
        || trimmed.starts_with("~\\")
        || is_blocked_network_or_device_path(trimmed)
    {
        return None;
    }

    probe_local_file_stamp(Path::new(trimmed))
}

/// Rejects Windows UNC network shares (`\\host\share`, `//host/share`) and Win32 device paths
/// (`\\?\`, `\\.\`) so Markdown images cannot trigger implicit SMB/NTLM network connections or
/// device reads.
pub fn is_blocked_network_or_device_path(raw: &str) -> bool {
    is_network_or_device_path(raw)
}

/// Payload emitted when the user clicks an image in the transcript to open the lightbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageLightboxRequest {
    pub images: Vec<ImageGalleryItem>,
    pub initial_index: usize,
}

pub type ImageOpenHandler = Rc<dyn Fn(ImageLightboxRequest, &mut Window, &mut App)>;

/// Payload emitted when the user right-clicks an image in the transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageContextMenuRequest {
    pub position: Point<Pixels>,
    pub gallery: ImageLightboxRequest,
}

pub type ImageContextMenuHandler = Rc<dyn Fn(ImageContextMenuRequest, &mut Window, &mut App)>;

pub type ImageUrlOpenHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

/// Toast feedback emitted by asynchronous image copy or save operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageActionNotice {
    Copied,
    CopyFailed(SharedString),
    Saved(SharedString),
    SaveFailed(SharedString),
}

/// Raw bytes resolved for an `ImageSourceRef` by the app-provided loader.
#[derive(Clone, Debug)]
pub struct LoadedImageBytes {
    pub bytes: Vec<u8>,
    pub media_type: Option<String>,
    pub reveal_path: Option<PathBuf>,
    pub file_stamp: Option<LocalFileStamp>,
}

/// Callback supplied by `nmd_app` to load blob or local image bytes off the UI thread.
pub type ImageByteLoader =
    Arc<dyn Fn(&ImageSourceRef) -> Result<LoadedImageBytes, String> + Send + Sync>;

/// Decoded image texture and metadata stored in the bounded LRU cache.
#[derive(Clone)]
pub struct DecodedImageAsset {
    pub render_image: Arc<RenderImage>,
    pub natural_width: u32,
    pub natural_height: u32,
    pub byte_length: u64,
    pub gpu_bytes: usize,
    pub reveal_path: Option<PathBuf>,
}

#[derive(Clone)]
pub enum ImageCacheEntry {
    Ready(DecodedImageAsset),
    Failed(SharedString),
}

impl ImageCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize {
        match self {
            Self::Ready(asset) => asset.gpu_bytes.max(64),
            Self::Failed(_) => 64,
        }
    }
}

/// Diagnostic snapshot of the bounded transcript image cache.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImageCacheStats {
    pub entries: usize,
    pub total_gpu_bytes: usize,
    pub in_flight: usize,
    pub pending_gpu_drops: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageCacheKey {
    sip_hash: u64,
    fnv_hash: u64,
    len: usize,
    tier: ImageLoadTier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ImageDimensionKey {
    sip_hash: u64,
    fnv_hash: u64,
    len: usize,
}

/// Pending asynchronous decode request collected during render and dispatched afterward.
#[derive(Clone)]
pub struct ImageDecodeRequest {
    pub key: ImageCacheKey,
    pub source: ImageSourceRef,
    pub tier: ImageLoadTier,
    pub media_epoch: u64,
    pub known_stamp: Option<LocalFileStamp>,
    pub is_revalidation: bool,
}

/// Classification of a Markdown `![alt](src)` target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownImageTarget {
    Local(ImageSourceRef),
    ExternalUrl(SharedString),
}

impl GpuCacheEntry for ImageCacheEntry {
    fn estimated_gpu_bytes(&self) -> usize {
        ImageCacheEntry::estimated_gpu_bytes(self)
    }

    fn into_render_image(self) -> Option<Arc<RenderImage>> {
        match self {
            Self::Ready(asset) => Some(asset.render_image),
            Self::Failed(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalImageCacheMeta {
    file_stamp: Option<LocalFileStamp>,
    verified_epoch: u64,
}

enum ImagePeek {
    Hit {
        entry: ImageCacheEntry,
        needs_revalidation: bool,
        known_stamp: Option<LocalFileStamp>,
    },
    InFlight,
    Miss,
}

struct ImageCacheState {
    cache: BoundedGpuCache<ImageCacheKey, ImageCacheEntry>,
    in_flight: FxHashSet<ImageCacheKey>,
    revalidating: FxHashSet<ImageCacheKey>,
    local_meta: FxHashMap<ImageCacheKey, LocalImageCacheMeta>,
    known_dimensions: TwoGenCache<ImageDimensionKey, (u32, u32)>,
}

impl ImageCacheState {
    fn new() -> Self {
        Self {
            cache: BoundedGpuCache::new(MAX_IMAGE_CACHE_ENTRIES, MAX_IMAGE_CACHE_BYTES),
            in_flight: FxHashSet::default(),
            revalidating: FxHashSet::default(),
            local_meta: FxHashMap::default(),
            known_dimensions: TwoGenCache::new(KNOWN_DIMENSIONS_GEN_LIMIT),
        }
    }

    fn peek_status(&mut self, key: &ImageCacheKey, is_local: bool, media_epoch: u64) -> ImagePeek {
        if let Some(entry) = self.cache.get_lru(key) {
            let (needs_revalidation, known_stamp) = if is_local && media_epoch > 0 {
                let meta = self.local_meta.get(key).copied();
                let verified = meta.map_or(0, |m| m.verified_epoch);
                let stale = media_epoch > verified && !self.revalidating.contains(key);

                (stale, meta.and_then(|m| m.file_stamp))
            } else {
                (false, None)
            };

            ImagePeek::Hit {
                entry,
                needs_revalidation,
                known_stamp,
            }
        } else if self.in_flight.contains(key) {
            ImagePeek::InFlight
        } else {
            ImagePeek::Miss
        }
    }

    fn clear(&mut self) {
        self.cache.clear();
        self.in_flight.clear();
        self.revalidating.clear();
        self.local_meta.clear();
        self.known_dimensions.clear();
    }

    fn prune_stale_local_meta(&mut self) {
        if self.local_meta.len() > MAX_IMAGE_CACHE_ENTRIES * 4 {
            let cache = &self.cache;

            self.local_meta.retain(|key, _| cache.contains_key(key));
        }
    }
}

thread_local! {
    static IMAGE_CACHE: RefCell<ImageCacheState> = RefCell::new(ImageCacheState::new());
}

/// Returns total decoded RGBA pixel bytes currently retained in the thread-local image cache.
pub fn image_cache_memory_bytes() -> usize {
    IMAGE_CACHE.with(|cache| cache.borrow().cache.total_gpu_bytes())
}

struct ImageInFlightBatchGuard {
    in_flight: FxHashSet<ImageCacheKey>,
    revalidating: FxHashSet<ImageCacheKey>,
}

impl ImageInFlightBatchGuard {
    fn new(requests: &[ImageDecodeRequest]) -> Self {
        let mut in_flight = FxHashSet::default();
        let mut revalidating = FxHashSet::default();

        for req in requests {
            if req.is_revalidation {
                revalidating.insert(req.key);
            } else {
                in_flight.insert(req.key);
            }
        }

        Self {
            in_flight,
            revalidating,
        }
    }

    fn mark_completed(&mut self, key: &ImageCacheKey, is_revalidation: bool) {
        if is_revalidation {
            self.revalidating.remove(key);
        } else {
            self.in_flight.remove(key);
        }
    }
}

impl Drop for ImageInFlightBatchGuard {
    fn drop(&mut self) {
        if self.in_flight.is_empty() && self.revalidating.is_empty() {
            return;
        }

        IMAGE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();

            for key in self.in_flight.drain() {
                cache.in_flight.remove(&key);
            }

            for key in self.revalidating.drain() {
                cache.revalidating.remove(&key);
            }
        });
    }
}

fn compute_image_dimension_key(source: &ImageSourceRef) -> ImageDimensionKey {
    if let ImageSourceRef::DataUri { uri, digest } = source {
        return ImageDimensionKey {
            sip_hash: digest.sip_hash,
            fnv_hash: digest.fnv_hash,
            len: uri.len(),
        };
    }

    let mut sip = DefaultHasher::new();

    source.hash(&mut sip);

    let (tag, raw): (u8, &[u8]) = match source {
        ImageSourceRef::Blob { blob_id, .. } => (1, blob_id.as_str().as_bytes()),
        ImageSourceRef::LocalFile { path } => (2, path.as_bytes()),
        ImageSourceRef::DataUri { .. } => unreachable!("handled above"),
        ImageSourceRef::RemoteUrl { url } => (4, url.as_bytes()),
    };

    let mut fnv: u64 = FNV_OFFSET_BASIS ^ u64::from(tag);

    fnv_mix(&mut fnv, raw);

    ImageDimensionKey {
        sip_hash: sip.finish(),
        fnv_hash: fnv,
        len: raw.len(),
    }
}

pub fn compute_image_cache_key(source: &ImageSourceRef, tier: ImageLoadTier) -> ImageCacheKey {
    let dim_key = compute_image_dimension_key(source);

    ImageCacheKey {
        sip_hash: dim_key.sip_hash,
        fnv_hash: dim_key.fnv_hash,
        len: dim_key.len,
        tier,
    }
}

/// Returns previously observed natural dimensions `(width, height)` for `source`, surviving GPU
/// texture LRU eviction so loading placeholders preserve aspect ratios and avoid layout shift.
pub fn peek_image_dimensions(source: &ImageSourceRef) -> Option<(u32, u32)> {
    let dim_key = compute_image_dimension_key(source);

    IMAGE_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .known_dimensions
            .get_promoted(dim_key)
            .copied()
    })
}

/// Records known natural dimensions `(width, height)` for `source` in the UI-thread metadata cache.
#[cfg(test)]
pub fn record_image_dimensions(source: &ImageSourceRef, width: u32, height: u32) {
    if width == 0 || height == 0 {
        return;
    }

    let dim_key = compute_image_dimension_key(source);

    IMAGE_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .known_dimensions
            .insert(dim_key, (width, height));
    });
}

#[cfg(test)]
pub fn image_cache_stats() -> ImageCacheStats {
    IMAGE_CACHE.with(|cache| {
        let state = cache.borrow();

        ImageCacheStats {
            entries: state.cache.len(),
            total_gpu_bytes: state.cache.total_gpu_bytes(),
            in_flight: state.in_flight.len(),
            pending_gpu_drops: state.cache.pending_gpu_drops_len(),
        }
    })
}

/// Drains any evicted `Arc<RenderImage>` handles from the image cache and releases their GPU
/// atlas textures through GPUI.
pub(crate) fn flush_pending_image_gpu_drops(cx: &mut App) {
    let retired = IMAGE_CACHE.with(|cache| cache.borrow_mut().cache.take_pending_gpu_drops());

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Clears the transcript image cache and drops all cached GPU atlas textures.
pub fn clear_image_cache(cx: &mut App) {
    let retired = IMAGE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        cache.clear();

        cache.cache.take_pending_gpu_drops()
    });

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Test-only cache reset when no GPUI `App` context is available.
#[cfg(test)]
pub fn clear_image_cache_without_app() {
    IMAGE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        cache.clear();

        let _ = cache.cache.take_pending_gpu_drops();
    });
}

/// Epoch-aware cache lookup used during `render()`.
///
/// For `ImageSourceRef::LocalFile`, if a cached texture exists from an older `media_epoch`, the
/// existing texture is returned immediately (preventing loading-skeleton flicker) while a
/// background revalidation check is queued to detect on-disk rewrites.
pub fn peek_or_queue_image(
    source: &ImageSourceRef,
    tier: ImageLoadTier,
    media_epoch: u64,
    pending: &mut Vec<ImageDecodeRequest>,
) -> Option<ImageCacheEntry> {
    let key = compute_image_cache_key(source, tier);
    let is_local = matches!(source, ImageSourceRef::LocalFile { .. });

    match IMAGE_CACHE.with(|cache| cache.borrow_mut().peek_status(&key, is_local, media_epoch)) {
        ImagePeek::Hit {
            entry,
            needs_revalidation,
            known_stamp,
        } => {
            if needs_revalidation
                && pending.len() < MAX_QUEUED_IMAGE_DECODES
                && !pending
                    .iter()
                    .any(|req| req.key == key && req.is_revalidation)
            {
                pending.push(ImageDecodeRequest {
                    key,
                    source: source.clone(),
                    tier,
                    media_epoch,
                    known_stamp,
                    is_revalidation: true,
                });
            }

            return Some(entry);
        }
        ImagePeek::InFlight => return None,
        ImagePeek::Miss => {}
    }

    if pending.len() < MAX_QUEUED_IMAGE_DECODES
        && !pending
            .iter()
            .any(|req| req.key == key && !req.is_revalidation)
    {
        pending.push(ImageDecodeRequest {
            key,
            source: source.clone(),
            tier,
            media_epoch,
            known_stamp: None,
            is_revalidation: false,
        });
    }

    None
}

enum DecodedBatchOutcome {
    Unchanged {
        key: ImageCacheKey,
        verified_epoch: u64,
        is_revalidation: bool,
    },
    Replaced {
        key: ImageCacheKey,
        dim_key: ImageDimensionKey,
        entry: ImageCacheEntry,
        file_stamp: Option<LocalFileStamp>,
        verified_epoch: u64,
        is_local: bool,
        is_revalidation: bool,
    },
}

/// Dispatches deduplicated image decode and local-file revalidation jobs in bounded parallel
/// batches on GPUI's background executor and notifies `entity` on the foreground thread only when
/// at least one decoded texture or error state changed.
pub fn dispatch_image_requests<T: 'static>(
    requests: Vec<ImageDecodeRequest>,
    loader: Option<ImageByteLoader>,
    entity: WeakEntity<T>,
    cx: &mut App,
) {
    flush_pending_image_gpu_drops(cx);

    if requests.is_empty() {
        return;
    }

    let mut to_run = Vec::new();

    IMAGE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();

        for req in requests {
            if req.is_revalidation {
                if !cache.cache.contains_key(&req.key) || cache.revalidating.contains(&req.key) {
                    continue;
                }

                if cache.in_flight.len() + cache.revalidating.len() >= MAX_QUEUED_IMAGE_DECODES {
                    break;
                }

                cache.revalidating.insert(req.key);
                to_run.push(req);
            } else {
                if cache.cache.contains_key(&req.key) || cache.in_flight.contains(&req.key) {
                    continue;
                }

                if cache.in_flight.len() + cache.revalidating.len() >= MAX_QUEUED_IMAGE_DECODES {
                    break;
                }

                cache.in_flight.insert(req.key);
                to_run.push(req);
            }
        }
    });

    if to_run.is_empty() {
        return;
    }

    let svg_renderer = cx.svg_renderer();
    let bg_executor = cx.background_executor().clone();

    let mut in_flight_guard = ImageInFlightBatchGuard::new(&to_run);

    cx.spawn(async move |cx| {
        let mut remaining = to_run.into_iter();

        loop {
            let mut batch_tasks = Vec::with_capacity(MAX_CONCURRENT_IMAGE_DECODES);

            for req in remaining.by_ref().take(MAX_CONCURRENT_IMAGE_DECODES) {
                let loader_clone = loader.clone();
                let svg_clone = svg_renderer.clone();
                let source_clone = req.source;
                let tier = req.tier;
                let key = req.key;
                let media_epoch = req.media_epoch;
                let known_stamp = req.known_stamp;
                let is_revalidation = req.is_revalidation;

                batch_tasks.push(bg_executor.spawn(async move {
                    let dim_key = compute_image_dimension_key(&source_clone);
                    let is_local = matches!(source_clone, ImageSourceRef::LocalFile { .. });

                    if is_revalidation
                        && let Some(prev_stamp) = known_stamp
                        && let ImageSourceRef::LocalFile { path } = &source_clone
                        && probe_local_file_stamp_str(path.as_ref()) == Some(prev_stamp)
                    {
                        return DecodedBatchOutcome::Unchanged {
                            key,
                            verified_epoch: media_epoch,
                            is_revalidation,
                        };
                    }

                    match catch_unwind(AssertUnwindSafe(|| {
                        load_and_decode_image_with_stamp(
                            &source_clone,
                            tier,
                            known_stamp.filter(|_| is_revalidation),
                            loader_clone.as_ref(),
                            &svg_clone,
                        )
                    })) {
                        Ok(LoadDecodeResult::Unchanged) => DecodedBatchOutcome::Unchanged {
                            key,
                            verified_epoch: media_epoch,
                            is_revalidation,
                        },
                        Ok(LoadDecodeResult::Decoded { entry, file_stamp }) => {
                            DecodedBatchOutcome::Replaced {
                                key,
                                dim_key,
                                entry,
                                file_stamp,
                                verified_epoch: media_epoch,
                                is_local,
                                is_revalidation,
                            }
                        }
                        Err(_) => DecodedBatchOutcome::Replaced {
                            key,
                            dim_key,
                            entry: ImageCacheEntry::Failed(SharedString::from(
                                "image decode panicked",
                            )),
                            file_stamp: None,
                            verified_epoch: media_epoch,
                            is_local,
                            is_revalidation,
                        },
                    }
                }));
            }

            if batch_tasks.is_empty() {
                break;
            }

            let mut decoded_batch = Vec::with_capacity(batch_tasks.len());

            for task in batch_tasks {
                decoded_batch.push(task.await);
            }

            let mut any_visual_change = false;

            let retired = IMAGE_CACHE.with(|cache| {
                let mut cache = cache.borrow_mut();

                for outcome in decoded_batch {
                    match outcome {
                        DecodedBatchOutcome::Unchanged {
                            key,
                            verified_epoch,
                            is_revalidation,
                        } => {
                            in_flight_guard.mark_completed(&key, is_revalidation);

                            let still_tracked = if is_revalidation {
                                cache.revalidating.remove(&key)
                            } else {
                                cache.in_flight.remove(&key)
                            };

                            if still_tracked && let Some(meta) = cache.local_meta.get_mut(&key) {
                                meta.verified_epoch = meta.verified_epoch.max(verified_epoch);
                            }
                        }
                        DecodedBatchOutcome::Replaced {
                            key,
                            dim_key,
                            entry,
                            file_stamp,
                            verified_epoch,
                            is_local,
                            is_revalidation,
                        } => {
                            in_flight_guard.mark_completed(&key, is_revalidation);

                            let still_tracked = if is_revalidation {
                                cache.revalidating.remove(&key)
                            } else {
                                cache.in_flight.remove(&key)
                            };

                            if still_tracked {
                                let same_failure = is_revalidation
                                    && matches!(
                                        (cache.cache.peek(&key), &entry),
                                        (
                                            Some(ImageCacheEntry::Failed(prev)),
                                            ImageCacheEntry::Failed(next)
                                        ) if prev == *next
                                    );

                                if let ImageCacheEntry::Ready(asset) = &entry {
                                    cache.known_dimensions.insert(
                                        dim_key,
                                        (asset.natural_width, asset.natural_height),
                                    );
                                }

                                if is_local {
                                    cache.local_meta.insert(
                                        key,
                                        LocalImageCacheMeta {
                                            file_stamp,
                                            verified_epoch,
                                        },
                                    );
                                }

                                if !same_failure {
                                    cache.cache.insert(key, entry);
                                    cache.prune_stale_local_meta();

                                    any_visual_change = true;
                                }
                            } else if let Some(image) = entry.into_render_image() {
                                cache.cache.queue_gpu_drop(image);
                            }
                        }
                    }
                }

                cache.cache.take_pending_gpu_drops()
            });

            if !retired.is_empty() || any_visual_change {
                cx.update(|cx| {
                    for render_image in retired {
                        cx.drop_image(render_image, None);
                    }

                    if any_visual_change {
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

/// Decodes a single image at full lightbox resolution off-cache so the lightbox controls its own
/// GPU texture lifecycle via `cx.drop_image(...)`.
pub fn decode_image_for_lightbox(
    source: &ImageSourceRef,
    loader: Option<&ImageByteLoader>,
    svg_renderer: &SvgRenderer,
) -> Result<DecodedImageAsset, String> {
    match load_and_decode_image(source, ImageLoadTier::Full, loader, svg_renderer) {
        ImageCacheEntry::Ready(asset) => Ok(asset),
        ImageCacheEntry::Failed(message) => Err(message.to_string()),
    }
}

/// Loads raw image bytes formatted as a GPUI `Image` suitable for clipboard copy.
pub fn load_gpui_image_for_clipboard(
    source: &ImageSourceRef,
    loader: Option<&ImageByteLoader>,
) -> Result<GpuiImage, String> {
    let loaded = load_raw_image_bytes(source, loader)?;

    let format = detect_gpui_image_format(&loaded.bytes, loaded.media_type.as_deref())
        .ok_or_else(|| "Unsupported image format".to_string())?;

    Ok(GpuiImage::from_bytes(format, loaded.bytes))
}

/// Loads raw image bytes for exporting or saving to disk off the UI thread.
pub fn load_raw_image_bytes_for_export(
    source: &ImageSourceRef,
    loader: Option<&ImageByteLoader>,
) -> Result<LoadedImageBytes, String> {
    load_raw_image_bytes(source, loader)
}

/// Replaces invalid path characters so `raw` is safe as a single filename component.
pub(crate) fn sanitize_filename_component(raw: &str, fallback: &str) -> String {
    let mut clean: String = raw
        .trim()
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();

    clean = clean.trim_matches([' ', '.']).to_string();

    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

/// Derives a sanitized filename with a previewable extension for the Save-As dialog.
pub fn suggested_image_filename(item: &ImageGalleryItem) -> String {
    let clean = sanitize_filename_component(item.source.display_label().as_ref(), "image");

    if is_previewable_image_path(&clean) {
        return clean;
    }

    let ext = match &item.source {
        ImageSourceRef::Blob { media_type, .. } => extension_from_media_type(media_type),
        ImageSourceRef::DataUri { uri, .. } => uri
            .strip_prefix("data:")
            .and_then(|rest| rest.split([';', ',']).next())
            .map(extension_from_media_type)
            .unwrap_or("png"),
        ImageSourceRef::LocalFile { .. } | ImageSourceRef::RemoteUrl { .. } => "png",
    };

    if clean
        .rsplit_once('.')
        .is_some_and(|(_, existing)| existing.eq_ignore_ascii_case(ext))
    {
        clean
    } else {
        format!("{clean}.{ext}")
    }
}

/// Chooses the default initial directory for the Save-As dialog for `source`.
pub fn default_image_save_dir(source: &ImageSourceRef, workspace_root: Option<&str>) -> PathBuf {
    if let ImageSourceRef::LocalFile { path } = source
        && let Some(parent) = Path::new(path.as_ref()).parent()
        && parent.is_dir()
    {
        return parent.to_path_buf();
    }

    if let Some(root) = workspace_root.map(str::trim).filter(|r| !r.is_empty()) {
        let dir = PathBuf::from(root);

        if dir.is_dir() {
            return dir;
        }
    }

    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Loads an image off the UI thread, writes it to the system clipboard, and reports the result.
pub(crate) fn spawn_copy_image_to_clipboard<T: 'static>(
    load_image: impl FnOnce() -> Result<GpuiImage, String> + Send + 'static,
    on_done: impl FnOnce(&mut T, Result<(), String>, &mut Context<T>) + 'static,
    cx: &mut Context<T>,
) {
    let bg = cx.background_executor().clone();

    cx.spawn(async move |this, cx| {
        let result = bg.spawn(async move { load_image() }).await;

        let _ = this.update(cx, |view, cx| match result {
            Ok(gpui_img) => {
                cx.write_to_clipboard(ClipboardItem::new_image(&gpui_img));

                on_done(view, Ok(()), cx);
            }
            Err(err) => on_done(view, Err(err), cx),
        });
    })
    .detach();
}

/// Resolves the default Save-As directory off the UI thread, opens the native Save-As dialog,
/// loads raw image bytes off the UI thread, writes them to the chosen path, and reports the saved
/// filename (or `Ok(None)` if cancelled).
pub(crate) fn spawn_save_image_with_prompt<T: 'static>(
    resolve_dir: impl FnOnce() -> PathBuf + Send + 'static,
    suggested_name: String,
    load_bytes: impl FnOnce() -> Result<Vec<u8>, String> + Send + 'static,
    on_done: impl FnOnce(&mut T, Result<Option<SharedString>, String>, &mut Context<T>) + 'static,
    cx: &mut Context<T>,
) {
    let bg = cx.background_executor().clone();

    cx.spawn(async move |this, cx| {
        let default_dir = bg.spawn(async move { resolve_dir() }).await;

        let path_rx = cx.update(|cx| cx.prompt_for_new_path(&default_dir, Some(&suggested_name)));

        let Ok(prompt_result) = path_rx.await else {
            return;
        };

        let target_path = match prompt_result {
            Ok(Some(path)) => path,
            Ok(None) => {
                let _ = this.update(cx, |view, cx| on_done(view, Ok(None), cx));

                return;
            }
            Err(err) => {
                let _ = this.update(cx, |view, cx| {
                    on_done(view, Err(err.to_string()), cx);
                });

                return;
            }
        };

        let write_path = target_path.clone();

        let write_result = bg
            .spawn(async move {
                let bytes = load_bytes()?;

                fs::write(&write_path, &bytes)
                    .map_err(|err| format!("Could not write image file: {err}"))
            })
            .await;

        let filename = target_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| SharedString::from(name.to_string()))
            .unwrap_or_else(|| SharedString::from(suggested_name));

        let _ = this.update(cx, |view, cx| match write_result {
            Ok(()) => on_done(view, Ok(Some(filename)), cx),
            Err(err) => on_done(view, Err(err), cx),
        });
    })
    .detach();
}

/// Attaches a right-click context-menu trigger to any interactive image tile or frame.
pub(crate) fn attach_image_context_menu<E: InteractiveElement>(
    el: E,
    gallery: Rc<[ImageGalleryItem]>,
    index: usize,
    on_context_menu: Option<&ImageContextMenuHandler>,
) -> E {
    let Some(handler) = on_context_menu.cloned() else {
        return el;
    };

    el.on_mouse_down(
        MouseButton::Right,
        move |event: &MouseDownEvent, window, cx| {
            window.prevent_default();
            cx.stop_propagation();

            handler(
                ImageContextMenuRequest {
                    position: event.position,
                    gallery: ImageLightboxRequest {
                        images: gallery.to_vec(),
                        initial_index: index,
                    },
                },
                window,
                cx,
            );
        },
    )
}

/// Returns true when `raw_path` ends with a locally previewable image extension.
pub fn is_previewable_image_path(raw_path: &str) -> bool {
    let trimmed = strip_query_and_fragment(raw_path.trim());

    if trimmed.is_empty() {
        return false;
    }

    Path::new(trimmed)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico" | "tif" | "tiff" | "svg"
            )
        })
}

/// Resolves a local image path (relative or absolute) into a gallery item for preview.
pub fn resolve_local_image_gallery_item(
    raw_path: &str,
    workspace_root: Option<&str>,
    alt: Option<SharedString>,
) -> Option<ImageGalleryItem> {
    if !is_previewable_image_path(raw_path) {
        return None;
    }

    match classify_markdown_image_src(raw_path, workspace_root)? {
        MarkdownImageTarget::Local(source) => Some(ImageGalleryItem::from_source(source, alt)),
        MarkdownImageTarget::ExternalUrl(_) => None,
    }
}

fn strip_query_and_fragment(raw: &str) -> &str {
    let cut = raw.find(['?', '#']).unwrap_or(raw.len());

    &raw[..cut]
}

/// Classifies a Markdown `![alt](src)` target into either a locally renderable `ImageSourceRef`
/// or an external `http(s)://` URL that should not be fetched automatically.
pub fn classify_markdown_image_src(
    raw_src: &str,
    workspace_root: Option<&str>,
) -> Option<MarkdownImageTarget> {
    classify_markdown_image_src_with_home_prehashed(raw_src, None, None, workspace_root, None)
}

/// Zero-copy / pre-digested variant used by Markdown rendering so multi-MB `data:image/...` URIs
/// share their `SharedString` buffer and parse-time `ContentDigest` without per-frame allocation
/// or hashing.
pub(crate) fn classify_markdown_image_shared(
    raw_src: &SharedString,
    precomputed_digest: Option<ContentDigest>,
    workspace_root: Option<&str>,
) -> Option<MarkdownImageTarget> {
    classify_markdown_image_src_with_home_prehashed(
        raw_src.as_ref(),
        Some(raw_src),
        precomputed_digest,
        workspace_root,
        None,
    )
}

#[cfg(test)]
fn classify_markdown_image_src_with_home(
    raw_src: &str,
    workspace_root: Option<&str>,
    home_dir: Option<&str>,
) -> Option<MarkdownImageTarget> {
    classify_markdown_image_src_with_home_prehashed(raw_src, None, None, workspace_root, home_dir)
}

fn shared_trimmed(raw_src: &str, shared: Option<&SharedString>, trimmed: &str) -> SharedString {
    if let Some(shared) = shared
        && trimmed.len() == raw_src.len()
    {
        return shared.clone();
    }

    SharedString::from(trimmed.to_string())
}

fn classify_markdown_image_src_with_home_prehashed(
    raw_src: &str,
    shared: Option<&SharedString>,
    precomputed_digest: Option<ContentDigest>,
    workspace_root: Option<&str>,
    home_dir: Option<&str>,
) -> Option<MarkdownImageTarget> {
    let trimmed = raw_src.trim();

    if trimmed.is_empty() {
        return None;
    }

    if starts_with_ignore_ascii_case(trimmed, "http://")
        || starts_with_ignore_ascii_case(trimmed, "https://")
    {
        return Some(MarkdownImageTarget::ExternalUrl(shared_trimmed(
            raw_src, shared, trimmed,
        )));
    }

    if starts_with_ignore_ascii_case(trimmed, "data:image/") {
        let uri = shared_trimmed(raw_src, shared, trimmed);
        let digest = precomputed_digest.filter(|_| trimmed.len() == raw_src.len());

        return Some(MarkdownImageTarget::Local(
            ImageSourceRef::data_uri_with_digest(uri, digest),
        ));
    }

    if starts_with_ignore_ascii_case(trimmed, "file://") {
        let file_path = parse_file_uri_to_local_path(strip_query_and_fragment(trimmed))?;

        if is_blocked_network_or_device_path(&file_path) {
            return None;
        }

        return Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
            path: SharedString::from(file_path),
        }));
    }

    let clean = strip_windows_drive_leading_slash(strip_query_and_fragment(trimmed).trim());

    if clean.is_empty()
        || is_blocked_network_or_device_path(clean)
        || has_non_drive_uri_scheme(clean)
    {
        return None;
    }

    if clean == "~" {
        return None;
    }

    if let Some(rel_home) = clean
        .strip_prefix("~/")
        .or_else(|| clean.strip_prefix("~\\"))
    {
        if rel_home.is_empty() {
            return None;
        }

        let resolved = match home_dir.map(str::trim).filter(|home| !home.is_empty()) {
            Some(home) => join_local_path(home, rel_home),
            None => format!("~/{}", rel_home.replace('\\', "/")),
        };

        return Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
            path: SharedString::from(resolved),
        }));
    }

    if is_absolute_local_path(clean) {
        return Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
            path: SharedString::from(clean.to_string()),
        }));
    }

    let root = workspace_root?.trim();

    if root.is_empty() {
        return None;
    }

    let joined = join_local_path(root, clean);

    Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
        path: SharedString::from(joined),
    }))
}

fn is_absolute_local_path(path: &str) -> bool {
    path.starts_with('/') || is_windows_drive_path(path) || Path::new(path).is_absolute()
}

fn has_non_drive_uri_scheme(input: &str) -> bool {
    let Some(colon) = input.find(':') else {
        return false;
    };

    if colon == 1 && is_windows_drive_path(input) {
        return false;
    }

    let prefix = &input[..colon];

    !prefix.is_empty()
        && prefix.as_bytes()[0].is_ascii_alphabetic()
        && prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

fn join_local_path(root: &str, relative: &str) -> String {
    let use_backslash = root.contains('\\') && !root.contains('/');

    let sep = if use_backslash { '\\' } else { '/' };

    let mut rel = relative;

    while let Some(stripped) = rel.strip_prefix("./").or_else(|| rel.strip_prefix(".\\")) {
        rel = stripped;
    }

    let normalized_rel = if use_backslash {
        rel.replace('/', "\\")
    } else {
        rel.replace('\\', "/")
    };

    let root_is_bare_root = root == "/"
        || (root.len() == 3
            && root.as_bytes()[0].is_ascii_alphabetic()
            && root.as_bytes()[1] == b':'
            && matches!(root.as_bytes()[2], b'/' | b'\\'));

    let trimmed_root = if root_is_bare_root {
        root
    } else {
        root.trim_end_matches(['/', '\\'])
    };

    if normalized_rel.is_empty() {
        return trimmed_root.to_string();
    }

    if trimmed_root.ends_with(['/', '\\']) {
        format!("{trimmed_root}{normalized_rel}")
    } else {
        format!("{trimmed_root}{sep}{normalized_rel}")
    }
}

enum LoadDecodeResult {
    Unchanged,
    Decoded {
        entry: ImageCacheEntry,
        file_stamp: Option<LocalFileStamp>,
    },
}

fn load_and_decode_image_with_stamp(
    source: &ImageSourceRef,
    tier: ImageLoadTier,
    skip_if_stamp_matches: Option<LocalFileStamp>,
    loader: Option<&ImageByteLoader>,
    svg_renderer: &SvgRenderer,
) -> LoadDecodeResult {
    let loaded = match load_raw_image_bytes(source, loader) {
        Ok(loaded) => loaded,
        Err(message) => {
            return LoadDecodeResult::Decoded {
                entry: ImageCacheEntry::Failed(SharedString::from(message)),
                file_stamp: None,
            };
        }
    };

    if let Some(prev_stamp) = skip_if_stamp_matches
        && loaded.file_stamp == Some(prev_stamp)
    {
        return LoadDecodeResult::Unchanged;
    }

    let file_stamp = loaded.file_stamp;

    let entry = match decode_image_bytes_for_tier(
        &loaded.bytes,
        loaded.media_type.as_deref(),
        loaded.reveal_path,
        tier,
        svg_renderer,
    ) {
        Ok(asset) => ImageCacheEntry::Ready(asset),
        Err(message) => ImageCacheEntry::Failed(SharedString::from(message)),
    };

    LoadDecodeResult::Decoded { entry, file_stamp }
}

fn load_and_decode_image(
    source: &ImageSourceRef,
    tier: ImageLoadTier,
    loader: Option<&ImageByteLoader>,
    svg_renderer: &SvgRenderer,
) -> ImageCacheEntry {
    match load_and_decode_image_with_stamp(source, tier, None, loader, svg_renderer) {
        LoadDecodeResult::Decoded { entry, .. } => entry,
        LoadDecodeResult::Unchanged => unreachable!("skip_if_stamp_matches is None"),
    }
}

fn load_raw_image_bytes(
    source: &ImageSourceRef,
    loader: Option<&ImageByteLoader>,
) -> Result<LoadedImageBytes, String> {
    if let ImageSourceRef::DataUri { uri, .. } = source {
        return decode_data_uri(uri);
    }

    if let Some(loader) = loader {
        return loader(source);
    }

    match source {
        ImageSourceRef::LocalFile { .. } => Err("Image loader unavailable".to_string()),
        ImageSourceRef::Blob { .. } => Err("Blob store unavailable".to_string()),
        ImageSourceRef::RemoteUrl { .. } => Err("Remote image loader unavailable".to_string()),
        ImageSourceRef::DataUri { .. } => unreachable!("handled above"),
    }
}

pub fn decode_image_bytes_for_tier(
    bytes: &[u8],
    media_type_hint: Option<&str>,
    reveal_path: Option<PathBuf>,
    tier: ImageLoadTier,
    svg_renderer: &SvgRenderer,
) -> Result<DecodedImageAsset, String> {
    if bytes.is_empty() {
        return Err("Empty image payload".to_string());
    }

    let byte_length = bytes.len() as u64;

    let is_svg = media_type_hint.is_some_and(|mime| mime.to_ascii_lowercase().contains("svg"))
        || looks_like_svg(bytes);

    if is_svg {
        let render_image = svg_renderer
            .render_single_frame(bytes, 1.0)
            .map_err(|err| format!("Failed to render SVG: {err}"))?;

        let size = render_image.size(0);
        let width = u32::try_from(i32::from(size.width)).unwrap_or(1).max(1);
        let height = u32::try_from(i32::from(size.height)).unwrap_or(1).max(1);

        validate_image_dimensions(width, height)?;

        let gpu_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);

        return Ok(DecodedImageAsset {
            render_image,
            natural_width: width,
            natural_height: height,
            byte_length,
            gpu_bytes,
            reveal_path,
        });
    }

    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| format!("Failed to inspect image header: {err}"))?;

    let guessed_format = reader.format();

    let (header_w, header_h) = reader
        .into_dimensions()
        .map_err(|err| format!("Unsupported or invalid image: {err}"))?;

    validate_image_dimensions(header_w, header_h)?;

    let format = guessed_format.ok_or_else(|| "Unknown image format".to_string())?;

    let mut decoder = ImageReader::with_format(Cursor::new(bytes), format)
        .into_decoder()
        .map_err(|err| format!("Failed to create image decoder: {err}"))?;

    let orientation = decoder.orientation().ok();

    let mut dynamic = DynamicImage::from_decoder(decoder)
        .map_err(|err| format!("Failed to decode image: {err}"))?;

    if let Some(orientation) = orientation {
        dynamic.apply_orientation(orientation);
    }

    let natural_width = dynamic.width().max(1);
    let natural_height = dynamic.height().max(1);

    validate_image_dimensions(natural_width, natural_height)?;

    let (target_w, target_h) =
        compute_downsampled_dimensions(natural_width, natural_height, tier.max_edge_px());

    let mut rgba = if target_w < natural_width || target_h < natural_height {
        resize(
            &dynamic.into_rgba8(),
            target_w,
            target_h,
            FilterType::Triangle,
        )
    } else {
        dynamic.into_rgba8()
    };

    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }

    let gpu_bytes = rgba.len();
    let render_image = Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(rgba), 1)));

    Ok(DecodedImageAsset {
        render_image,
        natural_width,
        natural_height,
        byte_length,
        gpu_bytes,
        reveal_path,
    })
}

pub fn validate_image_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err("Image has zero dimensions".to_string());
    }

    if width > MAX_IMAGE_EDGE_PX || height > MAX_IMAGE_EDGE_PX {
        return Err(format!(
            "Image dimensions ({width}x{height}) exceed {MAX_IMAGE_EDGE_PX}px limit"
        ));
    }

    let pixels = u64::from(width).saturating_mul(u64::from(height));

    if pixels > MAX_IMAGE_TOTAL_PIXELS {
        return Err(format!(
            "Image pixel count ({width}x{height}) exceeds safety limit"
        ));
    }

    Ok(())
}

pub fn compute_downsampled_dimensions(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let longest = width.max(height);

    if longest <= max_edge || longest == 0 {
        return (width.max(1), height.max(1));
    }

    let scale = f64::from(max_edge) / f64::from(longest);
    let next_w = ((f64::from(width) * scale).round() as u32).max(1);
    let next_h = ((f64::from(height) * scale).round() as u32).max(1);

    (next_w, next_h)
}

pub fn compute_inline_display_size(
    natural_width: u32,
    natural_height: u32,
    max_width: f32,
    max_height: f32,
) -> (f32, f32) {
    if natural_width == 0 || natural_height == 0 {
        return (240.0_f32.min(max_width), 160.0_f32.min(max_height));
    }

    let w = natural_width as f32;
    let h = natural_height as f32;
    let scale = (max_width / w).min(max_height / h).min(1.0);

    ((w * scale).max(48.0), (h * scale).max(48.0))
}

/// Computes inline display dimensions honoring optional HTML `width`/`height` attributes and
/// known natural dimensions, clamped proportionally inside `(max_width, max_height)`.
pub fn compute_inline_display_size_with_authored(
    natural: Option<(u32, u32)>,
    authored_width_px: Option<u32>,
    authored_height_px: Option<u32>,
    max_width: f32,
    max_height: f32,
) -> (f32, f32) {
    let valid_natural = natural.filter(|&(w, h)| w > 0 && h > 0);
    let aw = authored_width_px.filter(|&w| w > 0).map(|w| w as f32);
    let ah = authored_height_px.filter(|&h| h > 0).map(|h| h as f32);

    let (raw_w, raw_h) = match (aw, ah) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => {
            let h = valid_natural.map_or(w * (2.0 / 3.0), |(nw, nh)| w * (nh as f32 / nw as f32));

            (w, h)
        }
        (None, Some(h)) => {
            let w = valid_natural.map_or(h * (3.0 / 2.0), |(nw, nh)| h * (nw as f32 / nh as f32));

            (w, h)
        }
        (None, None) => {
            return match valid_natural {
                Some((nw, nh)) => compute_inline_display_size(nw, nh, max_width, max_height),
                None => (240.0_f32.min(max_width), 160.0_f32.min(max_height)),
            };
        }
    };

    let scale = (max_width / raw_w).min(max_height / raw_h).min(1.0);

    ((raw_w * scale).max(24.0), (raw_h * scale).max(24.0))
}

fn decode_data_uri(uri: &str) -> Result<LoadedImageBytes, String> {
    let rest = uri
        .strip_prefix("data:")
        .ok_or_else(|| "Invalid data URI".to_string())?;

    let (header, payload) = rest
        .split_once(',')
        .ok_or_else(|| "Malformed data URI payload".to_string())?;

    let is_base64 = header
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"));

    let media_type = header
        .split(';')
        .next()
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string);

    let bytes = if is_base64 {
        let compact: String = payload.chars().filter(|ch| !ch.is_whitespace()).collect();

        BASE64_STANDARD
            .decode(compact.as_bytes())
            .or_else(|_| BASE64_URL_SAFE.decode(compact.as_bytes()))
            .map_err(|err| format!("Invalid base64 image data: {err}"))?
    } else {
        percent_decode_bytes(payload)
    };

    if bytes.len() as u64 > MAX_LOCAL_IMAGE_FILE_BYTES {
        return Err("Embedded image exceeds size limit".to_string());
    }

    Ok(LoadedImageBytes {
        bytes,
        media_type,
        reveal_path: None,
        file_stamp: None,
    })
}

pub fn detect_media_type_from_bytes_and_path(bytes: &[u8], path: Option<&Path>) -> Option<String> {
    if looks_like_svg(bytes) {
        return Some("image/svg+xml".to_string());
    }

    if let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format()
        && let Some(fmt) = reader.format()
    {
        return Some(media_type_from_image_format(fmt).to_string());
    }

    path.and_then(|p| p.extension())
        .and_then(|ext| ext.to_str())
        .and_then(|ext| match ext.to_ascii_lowercase().as_str() {
            "png" => Some("image/png"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "webp" => Some("image/webp"),
            "gif" => Some("image/gif"),
            "svg" => Some("image/svg+xml"),
            "bmp" => Some("image/bmp"),
            "tif" | "tiff" => Some("image/tiff"),
            "ico" => Some("image/x-icon"),
            _ => None,
        })
        .map(str::to_string)
}

fn detect_gpui_image_format(bytes: &[u8], media_type: Option<&str>) -> Option<GpuiImageFormat> {
    if media_type.is_some_and(|mime| mime.to_ascii_lowercase().contains("svg"))
        || looks_like_svg(bytes)
    {
        return Some(GpuiImageFormat::Svg);
    }

    if let Ok(reader) = ImageReader::new(Cursor::new(bytes)).with_guessed_format()
        && let Some(fmt) = reader.format()
    {
        return match fmt {
            ImageFormat::Png => Some(GpuiImageFormat::Png),
            ImageFormat::Jpeg => Some(GpuiImageFormat::Jpeg),
            ImageFormat::WebP => Some(GpuiImageFormat::Webp),
            ImageFormat::Gif => Some(GpuiImageFormat::Gif),
            ImageFormat::Bmp => Some(GpuiImageFormat::Bmp),
            ImageFormat::Tiff => Some(GpuiImageFormat::Tiff),
            ImageFormat::Ico => Some(GpuiImageFormat::Ico),
            ImageFormat::Pnm => Some(GpuiImageFormat::Pnm),
            _ => None,
        };
    }

    None
}

fn media_type_from_image_format(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        ImageFormat::Gif => "image/gif",
        ImageFormat::Bmp => "image/bmp",
        ImageFormat::Tiff => "image/tiff",
        ImageFormat::Ico => "image/x-icon",
        ImageFormat::Pnm => "image/x-portable-anymap",
        _ => "application/octet-stream",
    }
}

fn extension_from_media_type(media_type: &str) -> &'static str {
    let lower = media_type.to_ascii_lowercase();

    if lower.contains("png") {
        "png"
    } else if lower.contains("jpeg") || lower.contains("jpg") {
        "jpg"
    } else if lower.contains("webp") {
        "webp"
    } else if lower.contains("gif") {
        "gif"
    } else if lower.contains("svg") {
        "svg"
    } else if lower.contains("bmp") {
        "bmp"
    } else if lower.contains("tif") {
        "tiff"
    } else if lower.contains("icon") || lower.contains("ico") {
        "ico"
    } else {
        "img"
    }
}

/// Renders a horizontal strip of fixed-size rounded image thumbnails for tool call image outputs,
/// checking local files for on-disk rewrites when `media_epoch` advances.
#[allow(clippy::too_many_arguments)]
pub fn render_image_thumbnail_strip_with_epoch(
    id_prefix: &str,
    items: &[ImageGalleryItem],
    tile_size: f32,
    media_epoch: u64,
    pending_images: &mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&ImageOpenHandler>,
    on_context_menu: Option<&ImageContextMenuHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border_hover = theme.border_strong;
    let gallery: Rc<[ImageGalleryItem]> = Rc::from(items);

    let mut strip = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .min_w_0();

    for (index, item) in items.iter().enumerate() {
        let cached = peek_or_queue_image(
            &item.source,
            ImageLoadTier::Thumbnail,
            media_epoch,
            pending_images,
        );

        let tile_id = SharedString::from(format!("{id_prefix}-img-{index}"));
        let debug_id = tile_id.clone();

        let (inner, tooltip_label): (AnyElement, SharedString) = match cached {
            Some(ImageCacheEntry::Ready(asset)) => (
                img(Arc::clone(&asset.render_image))
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
                item.label.clone(),
            ),
            Some(ImageCacheEntry::Failed(reason)) => (
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .px(px(6.0))
                    .bg(theme.bg_control)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .size(px(15.0))
                            .color(theme.fg_muted),
                    )
                    .into_any_element(),
                reason,
            ),
            None => (
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.bg_control)
                    .child(
                        Icon::new(IconName::Image)
                            .size(px(18.0))
                            .color(theme.fg_muted),
                    )
                    .into_any_element(),
                item.label.clone(),
            ),
        };

        let mut tile = div()
            .id(tile_id)
            .debug_selector(move || debug_id.to_string())
            .size(px(tile_size))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control)
            .overflow_hidden()
            .cursor_pointer()
            .hover(move |s| s.border_color(border_hover))
            .tooltip(tooltip_text(tooltip_label))
            .child(inner);

        if let Some(handler) = on_open_image.cloned() {
            let gallery_for_click = Rc::clone(&gallery);

            tile = tile
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    handler(
                        ImageLightboxRequest {
                            images: gallery_for_click.to_vec(),
                            initial_index: index,
                        },
                        window,
                        cx,
                    );
                });
        }

        tile = attach_image_context_menu(tile, Rc::clone(&gallery), index, on_context_menu);

        strip = strip.child(tile);
    }

    strip.into_any_element()
}

/// One image shown in a `WorkGroup` viewed-images strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewedImageStripItem {
    pub item: ImageGalleryItem,
    pub pending: bool,
}

fn build_ready_viewed_images_gallery(
    items: &[ViewedImageStripItem],
) -> Option<Rc<[ImageGalleryItem]>> {
    let ready_count = items.iter().filter(|entry| !entry.pending).count();

    if ready_count == 0 {
        return None;
    }

    let mut ready = Vec::with_capacity(ready_count);

    for entry in items {
        if !entry.pending {
            ready.push(entry.item.clone());
        }
    }

    Some(Rc::from(ready))
}

/// Renders a compact, aspect-ratio-preserving horizontal strip of images viewed or emitted by
/// tools inside a `WorkGroup`.
///
/// Pending items (from still-running `Read` calls) display a subtle loading placeholder without
/// issuing a premature filesystem read; clicking any ready image opens the entire work group's
/// non-pending image gallery in the lightbox.
#[allow(clippy::too_many_arguments)]
pub fn render_viewed_images_strip(
    id_prefix: &str,
    items: &[ViewedImageStripItem],
    max_item_width: f32,
    max_item_height: f32,
    media_epoch: u64,
    pending_images: &mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&ImageOpenHandler>,
    on_context_menu: Option<&ImageContextMenuHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border_hover = theme.border_strong;
    let gallery = build_ready_viewed_images_gallery(items);

    let mut strip = div()
        .flex()
        .flex_wrap()
        .items_end()
        .gap(px(8.0))
        .w_full()
        .min_w_0();

    let mut next_ready_idx = 0usize;

    for (slot_idx, entry) in items.iter().enumerate() {
        let tile_id = SharedString::from(format!("{id_prefix}-viewed-{slot_idx}"));
        let debug_id = tile_id.clone();

        if entry.pending {
            let placeholder = div()
                .id(tile_id)
                .debug_selector(move || debug_id.to_string())
                .w(px(112.0_f32.min(max_item_width)))
                .h(px(84.0_f32.min(max_item_height)))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .tooltip(tooltip_text(entry.item.label.clone()))
                .child(
                    Icon::new(IconName::Image)
                        .size(px(16.0))
                        .color(theme.fg_muted),
                )
                .child(
                    DotPulseSpinner::new(SharedString::from(format!(
                        "{id_prefix}-viewed-dots-{slot_idx}"
                    )))
                    .size(px(10.0))
                    .color(theme.fg_muted),
                );

            strip = strip.child(placeholder);

            continue;
        }

        let cached = peek_or_queue_image(
            &entry.item.source,
            ImageLoadTier::Thumbnail,
            media_epoch,
            pending_images,
        );

        let gallery_idx = next_ready_idx;

        next_ready_idx += 1;

        let card: AnyElement = match cached {
            Some(ImageCacheEntry::Ready(asset)) => {
                let (w, h) = compute_inline_display_size(
                    asset.natural_width,
                    asset.natural_height,
                    max_item_width,
                    max_item_height,
                );

                let mut frame = div()
                    .id(tile_id)
                    .debug_selector(move || debug_id.to_string())
                    .w(px(w))
                    .h(px(h))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_panel)
                    .overflow_hidden()
                    .cursor_pointer()
                    .hover(move |s| s.border_color(border_hover))
                    .tooltip(tooltip_text(entry.item.label.clone()))
                    .child(
                        img(Arc::clone(&asset.render_image))
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    );

                if let Some(gallery_ref) = gallery.as_ref() {
                    if let Some(handler) = on_open_image.cloned() {
                        let gallery_for_click = Rc::clone(gallery_ref);

                        frame = frame
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_click(move |_event: &ClickEvent, window, cx| {
                                cx.stop_propagation();

                                handler(
                                    ImageLightboxRequest {
                                        images: gallery_for_click.to_vec(),
                                        initial_index: gallery_idx,
                                    },
                                    window,
                                    cx,
                                );
                            });
                    }

                    frame = attach_image_context_menu(
                        frame,
                        Rc::clone(gallery_ref),
                        gallery_idx,
                        on_context_menu,
                    );
                }

                frame.into_any_element()
            }
            Some(ImageCacheEntry::Failed(reason)) => {
                let tile = div()
                    .id(tile_id)
                    .debug_selector(move || debug_id.to_string())
                    .w(px(112.0_f32.min(max_item_width)))
                    .h(px(84.0_f32.min(max_item_height)))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .px(px(6.0))
                    .tooltip(tooltip_text(reason))
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .size(px(15.0))
                            .color(theme.fg_muted),
                    )
                    .child(
                        div()
                            .max_w_full()
                            .text_size(px(10.5))
                            .text_color(theme.fg_muted)
                            .truncate()
                            .child(entry.item.label.clone()),
                    );

                if let Some(gallery_ref) = gallery.as_ref() {
                    attach_image_context_menu(
                        tile,
                        Rc::clone(gallery_ref),
                        gallery_idx,
                        on_context_menu,
                    )
                    .into_any_element()
                } else {
                    tile.into_any_element()
                }
            }
            None => {
                let (w, h) = match peek_image_dimensions(&entry.item.source) {
                    Some((nw, nh)) => {
                        compute_inline_display_size(nw, nh, max_item_width, max_item_height)
                    }
                    None => (128.0_f32.min(max_item_width), 92.0_f32.min(max_item_height)),
                };

                div()
                    .id(tile_id)
                    .debug_selector(move || debug_id.to_string())
                    .w(px(w))
                    .h(px(h))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .flex()
                    .items_center()
                    .justify_center()
                    .tooltip(tooltip_text(entry.item.label.clone()))
                    .child(
                        Icon::new(IconName::Image)
                            .size(px(18.0))
                            .color(theme.fg_muted),
                    )
                    .into_any_element()
            }
        };

        strip = strip.child(card);
    }

    strip.into_any_element()
}

/// Optional rendering parameters for [`render_inline_image_gallery`].
#[derive(Clone, Copy, Default)]
pub struct InlineImageRenderOpts<'a> {
    pub media_epoch: u64,
    pub shared_gallery: Option<(&'a Rc<[ImageGalleryItem]>, usize)>,
    pub on_context_menu: Option<&'a ImageContextMenuHandler>,
    pub on_open_url: Option<&'a ImageUrlOpenHandler>,
}

/// Renders an inline image card (or gallery of cards) inside assistant responses and Markdown
/// image blocks, preserving natural aspect ratios up to `max_width x max_height`.
#[allow(clippy::too_many_arguments)]
pub fn render_inline_image_gallery(
    id_prefix: &str,
    items: &[ImageGalleryItem],
    max_width: f32,
    max_height: f32,
    opts: InlineImageRenderOpts<'_>,
    pending_images: &mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&ImageOpenHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border_hover = theme.border_strong;

    let local_gallery: Option<Rc<[ImageGalleryItem]>> =
        opts.shared_gallery.is_none().then(|| Rc::from(items));

    let mut container = div()
        .flex()
        .flex_wrap()
        .items_start()
        .gap(px(10.0))
        .w_full()
        .min_w_0();

    for (index, item) in items.iter().enumerate() {
        let cached = peek_or_queue_image(
            &item.source,
            ImageLoadTier::Inline,
            opts.media_epoch,
            pending_images,
        );

        let card_id = SharedString::from(format!("{id_prefix}-inline-img-{index}"));
        let debug_id = card_id.clone();

        let (gallery_for_item, gallery_index) = match opts.shared_gallery {
            Some((shared, base_idx)) => (Rc::clone(shared), base_idx.saturating_add(index)),
            None => (
                Rc::clone(local_gallery.as_ref().expect("local gallery initialized")),
                index,
            ),
        };

        let card: AnyElement = match cached {
            Some(ImageCacheEntry::Ready(asset)) => {
                let (w, h) = compute_inline_display_size_with_authored(
                    Some((asset.natural_width, asset.natural_height)),
                    item.authored_width_px,
                    item.authored_height_px,
                    max_width,
                    max_height,
                );

                let caption = item.alt.clone().filter(|text| !text.trim().is_empty());

                let mut frame = div()
                    .id(card_id)
                    .debug_selector(move || debug_id.to_string())
                    .w(px(w))
                    .h(px(h))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_panel)
                    .overflow_hidden()
                    .cursor_pointer()
                    .hover(move |s| s.border_color(border_hover))
                    .tooltip(tooltip_text(item.label.clone()))
                    .child(
                        img(Arc::clone(&asset.render_image))
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    );

                if let Some(handler) = on_open_image.cloned() {
                    let gallery_for_click = Rc::clone(&gallery_for_item);

                    frame = frame
                        .on_mouse_down(MouseButton::Left, |_, window, cx| {
                            window.prevent_default();
                            cx.stop_propagation();
                        })
                        .on_click(move |_event: &ClickEvent, window, cx| {
                            cx.stop_propagation();

                            handler(
                                ImageLightboxRequest {
                                    images: gallery_for_click.to_vec(),
                                    initial_index: gallery_index,
                                },
                                window,
                                cx,
                            );
                        });
                }

                frame = attach_image_context_menu(
                    frame,
                    gallery_for_item,
                    gallery_index,
                    opts.on_context_menu,
                );

                if let Some(caption) = caption {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .max_w(px(max_width))
                        .child(frame)
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(theme.fg_muted)
                                .truncate()
                                .child(caption),
                        )
                        .into_any_element()
                } else {
                    frame.into_any_element()
                }
            }
            Some(ImageCacheEntry::Failed(reason)) => {
                let mut failed_card = div()
                    .id(card_id)
                    .debug_selector(move || debug_id.to_string())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .px(px(12.0))
                    .py(px(9.0))
                    .max_w(px(max_width))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_panel)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .flex_1()
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .size(px(14.0))
                                    .color(theme.fg_muted),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.fg_secondary)
                                            .truncate()
                                            .child(tr!(cx, "lightbox.load_failed")),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.fg_muted)
                                            .truncate()
                                            .child(reason),
                                    ),
                            ),
                    );

                if let ImageSourceRef::RemoteUrl { url } = &item.source
                    && let Some(on_open_url) = opts.on_open_url.cloned()
                {
                    let open_btn_id =
                        SharedString::from(format!("{id_prefix}-failed-open-{index}"));

                    let open_debug_id = open_btn_id.clone();
                    let target_url = url.clone();
                    let hover_bg = theme.bg_control_hover;

                    failed_card = failed_card.child(
                        div()
                            .id(open_btn_id)
                            .debug_selector(move || open_debug_id.to_string())
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .flex_shrink_0()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_control)
                            .cursor_pointer()
                            .text_size(px(11.5))
                            .text_color(theme.fg_secondary)
                            .hover(move |s| s.bg(hover_bg))
                            .child(tr!(cx, "lightbox.open_external"))
                            .child(
                                Icon::new(IconName::ExternalLink)
                                    .size(px(11.5))
                                    .color(theme.fg_muted),
                            )
                            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                window.prevent_default();
                                cx.stop_propagation();
                            })
                            .on_click(move |_event: &ClickEvent, window, cx| {
                                cx.stop_propagation();

                                on_open_url(target_url.clone(), window, cx);
                            }),
                    );
                }

                attach_image_context_menu(
                    failed_card,
                    gallery_for_item,
                    gallery_index,
                    opts.on_context_menu,
                )
                .into_any_element()
            }
            None => {
                let (w, h) = compute_inline_display_size_with_authored(
                    peek_image_dimensions(&item.source),
                    item.authored_width_px,
                    item.authored_height_px,
                    max_width,
                    max_height,
                );

                div()
                    .id(card_id)
                    .debug_selector(move || debug_id.to_string())
                    .w(px(w))
                    .h(px(h))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_control)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.0))
                    .child(
                        Icon::new(IconName::Image)
                            .size(px(20.0))
                            .color(theme.fg_muted),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "lightbox.loading")),
                    )
                    .into_any_element()
            }
        };

        container = container.child(card);
    }

    container.into_any_element()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use gpui::SvgRenderer;
    use image::{ImageFormat, Rgba, RgbaImage};

    use super::*;

    fn make_png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut buf = RgbaImage::new(width, height);

        for (x, y, pixel) in buf.enumerate_pixels_mut() {
            *pixel = Rgba([((x * 13) % 255) as u8, ((y * 29) % 255) as u8, 180, 255]);
        }

        let mut out = Cursor::new(Vec::new());

        DynamicImage::ImageRgba8(buf)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode test png");

        out.into_inner()
    }

    #[test]
    fn downsampling_and_dimension_guard_enforce_bounds() {
        assert_eq!(compute_downsampled_dimensions(400, 300, 512), (400, 300));
        assert_eq!(compute_downsampled_dimensions(2000, 1000, 512), (512, 256));
        assert_eq!(
            compute_downsampled_dimensions(1000, 4000, 1440),
            (360, 1440)
        );

        assert!(validate_image_dimensions(1920, 1080).is_ok());
        assert!(validate_image_dimensions(0, 100).is_err());
        assert!(validate_image_dimensions(9000, 100).is_err());
        assert!(validate_image_dimensions(7000, 7000).is_err());
    }

    #[test]
    fn decode_image_downsamples_thumbnail_and_preserves_natural_size() {
        let png = make_png_bytes(1024, 512);
        let svg_renderer = SvgRenderer::new(Arc::new(()));

        let decoded = decode_image_bytes_for_tier(
            &png,
            Some("image/png"),
            None,
            ImageLoadTier::Thumbnail,
            &svg_renderer,
        )
        .expect("decode thumbnail");

        assert_eq!(decoded.natural_width, 1024);
        assert_eq!(decoded.natural_height, 512);

        let size = decoded.render_image.size(0);

        assert_eq!(i32::from(size.width), 512);
        assert_eq!(i32::from(size.height), 256);
        assert_eq!(decoded.gpu_bytes, 512 * 256 * 4);
    }

    #[test]
    fn classify_markdown_image_handles_local_relative_file_data_and_external() {
        assert_eq!(
            classify_markdown_image_src("https://example.com/a.png", Some("/repo")),
            Some(MarkdownImageTarget::ExternalUrl(SharedString::from(
                "https://example.com/a.png"
            )))
        );

        assert_eq!(
            classify_markdown_image_src("./docs/arch.png", Some("/repo")),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("/repo/docs/arch.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src("./docs/arch.png?v=2#dark", Some("C:\\Projects\\App")),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("C:\\Projects\\App\\docs\\arch.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src("file:///tmp/my%20shot.png?raw=1#preview", None),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("/tmp/my shot.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src("file:///C:/Users/demo/my%20shot.png?v=1#top", None),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("C:/Users/demo/my shot.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src("FILE://localhost/C%3A/Users/demo/pic.png", None),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("C:/Users/demo/pic.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src("/C:/Users/demo/pic.png", None),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("C:/Users/demo/pic.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src("file://remote.example/share/pic.png", None),
            None
        );

        assert_eq!(
            classify_markdown_image_src_with_home(
                "~/Pictures/shot.png?cache=1#crop",
                Some("/repo"),
                Some("/Users/demo"),
            ),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("/Users/demo/Pictures/shot.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src_with_home(
                "~\\Pictures\\shot.png#zoom",
                None,
                Some("C:\\Users\\demo"),
            ),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("C:\\Users\\demo\\Pictures\\shot.png")
            }))
        );

        assert_eq!(
            classify_markdown_image_src_with_home("~", Some("/repo"), Some("/Users/demo")),
            None
        );

        assert_eq!(
            classify_markdown_image_src("javascript:alert(1)", Some("/repo")),
            None
        );

        let png = make_png_bytes(16, 16);
        let b64 = BASE64_STANDARD.encode(&png);
        let uri = format!("data:image/png;base64,{b64}");

        let target = classify_markdown_image_src(&uri, None).expect("data uri");

        let MarkdownImageTarget::Local(source) = target else {
            panic!("expected local data uri");
        };

        let loaded = load_raw_image_bytes(&source, None).expect("decode data uri");

        assert_eq!(loaded.bytes, png);
        assert_eq!(loaded.media_type.as_deref(), Some("image/png"));
    }

    #[test]
    fn lru_cache_eviction_queues_retired_gpu_textures() {
        clear_image_cache_without_app();

        let svg_renderer = SvgRenderer::new(Arc::new(()));
        let png = make_png_bytes(64, 64);

        let asset = decode_image_bytes_for_tier(
            &png,
            Some("image/png"),
            None,
            ImageLoadTier::Thumbnail,
            &svg_renderer,
        )
        .expect("decode sample");

        IMAGE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();

            for idx in 0..(MAX_IMAGE_CACHE_ENTRIES + 6) {
                let source = ImageSourceRef::LocalFile {
                    path: SharedString::from(format!("/tmp/img-{idx}.png")),
                };

                let key = compute_image_cache_key(&source, ImageLoadTier::Thumbnail);

                cache
                    .cache
                    .insert(key, ImageCacheEntry::Ready(asset.clone()));
            }
        });

        let stats = image_cache_stats();

        assert_eq!(stats.entries, MAX_IMAGE_CACHE_ENTRIES);
        assert_eq!(stats.pending_gpu_drops, 6);

        clear_image_cache_without_app();
    }

    #[test]
    fn blocked_unc_and_device_paths_are_rejected() {
        assert!(is_blocked_network_or_device_path(r"\\server\share\pic.png"));
        assert!(is_blocked_network_or_device_path("//server/share/pic.png"));
        assert!(is_blocked_network_or_device_path(
            r"\\?\C:\Projects\Demo\pic.png"
        ));
        assert!(!is_blocked_network_or_device_path(
            r"C:\Projects\Demo\pic.png"
        ));
        assert!(!is_blocked_network_or_device_path("/repo/pic.png"));

        assert_eq!(
            classify_markdown_image_src(r"\\server\share\pic.png", Some("/repo")),
            None
        );
        assert_eq!(
            classify_markdown_image_src("//server/share/pic.png", Some("/repo")),
            None
        );
        assert_eq!(
            classify_markdown_image_src(r"\\?\C:\Projects\Demo\pic.png", None),
            None
        );
    }

    #[test]
    fn authored_and_known_dimensions_size_inline_images_proportionally() {
        clear_image_cache_without_app();

        // Both width and height given -> fit proportionally inside max bounds.
        assert_eq!(
            compute_inline_display_size_with_authored(None, Some(400), Some(200), 520.0, 360.0),
            (400.0, 200.0)
        );
        assert_eq!(
            compute_inline_display_size_with_authored(None, Some(1040), Some(520), 520.0, 360.0),
            (520.0, 260.0)
        );

        // Width-only with known natural aspect ratio.
        assert_eq!(
            compute_inline_display_size_with_authored(
                Some((800, 400)),
                Some(300),
                None,
                520.0,
                360.0
            ),
            (300.0, 150.0)
        );

        // Known dimensions survive lookup across calls.
        let source = ImageSourceRef::LocalFile {
            path: SharedString::from("/repo/wide.png"),
        };

        assert_eq!(peek_image_dimensions(&source), None);

        record_image_dimensions(&source, 1200, 300);

        assert_eq!(peek_image_dimensions(&source), Some((1200, 300)));

        clear_image_cache_without_app();
    }

    #[test]
    fn epoch_revalidation_returns_existing_texture_without_flicker() {
        clear_image_cache_without_app();

        let svg_renderer = SvgRenderer::new(Arc::new(()));
        let png = make_png_bytes(64, 64);

        let asset = decode_image_bytes_for_tier(
            &png,
            Some("image/png"),
            None,
            ImageLoadTier::Inline,
            &svg_renderer,
        )
        .expect("decode sample");

        let source = ImageSourceRef::LocalFile {
            path: SharedString::from("/repo/chart.png"),
        };

        let key = compute_image_cache_key(&source, ImageLoadTier::Inline);

        IMAGE_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();

            cache
                .cache
                .insert(key, ImageCacheEntry::Ready(asset.clone()));

            cache.local_meta.insert(
                key,
                LocalImageCacheMeta {
                    file_stamp: Some(LocalFileStamp {
                        len: 100,
                        modified_nanos: 1,
                    }),
                    verified_epoch: 1,
                },
            );
        });

        let mut pending = Vec::new();

        // Same epoch -> hit, no revalidation request.
        assert!(matches!(
            peek_or_queue_image(&source, ImageLoadTier::Inline, 1, &mut pending),
            Some(ImageCacheEntry::Ready(_))
        ));
        assert!(pending.is_empty());

        // Newer epoch -> still immediately returns cached texture (zero flicker) AND queues revalidation.
        assert!(matches!(
            peek_or_queue_image(&source, ImageLoadTier::Inline, 2, &mut pending),
            Some(ImageCacheEntry::Ready(_))
        ));
        assert_eq!(pending.len(), 1);
        assert!(pending[0].is_revalidation);
        assert_eq!(pending[0].media_epoch, 2);
        assert_eq!(
            pending[0].known_stamp,
            Some(LocalFileStamp {
                len: 100,
                modified_nanos: 1,
            })
        );

        clear_image_cache_without_app();
    }

    #[test]
    fn suggested_image_filename_sanitizes_and_adds_extension() {
        let local_item = ImageGalleryItem::from_source(
            ImageSourceRef::LocalFile {
                path: SharedString::from("/repo/assets/hero.webp"),
            },
            None,
        );

        assert_eq!(suggested_image_filename(&local_item), "hero.webp");

        let blob_jpeg = ImageGalleryItem::from_source(
            ImageSourceRef::Blob {
                blob_id: BlobId::from("1234567890abcdef"),
                media_type: SharedString::from("image/jpeg"),
                byte_length: 128,
            },
            None,
        );

        assert_eq!(suggested_image_filename(&blob_jpeg), "image-12345678.jpg");

        let blob_unknown = ImageGalleryItem::from_source(
            ImageSourceRef::Blob {
                blob_id: BlobId::from("abcdef1234567890"),
                media_type: SharedString::from("application/octet-stream"),
                byte_length: 64,
            },
            None,
        );

        assert_eq!(
            suggested_image_filename(&blob_unknown),
            "image-abcdef12.img"
        );

        let data_svg = ImageGalleryItem::from_source(
            ImageSourceRef::data_uri("data:image/svg+xml;base64,PHN2Zy8+"),
            None,
        );

        assert_eq!(suggested_image_filename(&data_svg), "embedded-image.svg");

        let remote_with_query = ImageGalleryItem::from_source(
            ImageSourceRef::RemoteUrl {
                url: SharedString::from("https://example.com/pics/banner.jpg?w=600#top"),
            },
            None,
        );

        assert_eq!(suggested_image_filename(&remote_with_query), "banner.jpg");

        let remote_unsafe = ImageGalleryItem::from_source(
            ImageSourceRef::RemoteUrl {
                url: SharedString::from("https://example.com/a:b*c?v=1"),
            },
            None,
        );

        assert_eq!(suggested_image_filename(&remote_unsafe), "a_b_c.png");
    }

    #[test]
    fn default_image_save_dir_prefers_local_parent_then_workspace_root() {
        use std::process;

        let root = env::temp_dir().join(format!("nmd-image-save-dir-test-{}", process::id()));
        let nested = root.join("nested");

        let _ = fs::remove_dir_all(&root);

        fs::create_dir_all(&nested).expect("create temp test dirs");

        let local_source = ImageSourceRef::LocalFile {
            path: SharedString::from(nested.join("shot.png").to_string_lossy().to_string()),
        };

        assert_eq!(
            default_image_save_dir(&local_source, Some(root.to_string_lossy().as_ref())),
            nested
        );

        let remote_source = ImageSourceRef::RemoteUrl {
            url: SharedString::from("https://example.com/shot.png"),
        };

        assert_eq!(
            default_image_save_dir(&remote_source, Some(root.to_string_lossy().as_ref())),
            root
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn viewed_images_gallery_skips_allocation_for_pending_only_and_preserves_ready_order() {
        let make_item = |label: &str, pending: bool| ViewedImageStripItem {
            item: ImageGalleryItem {
                source: ImageSourceRef::LocalFile {
                    path: SharedString::from(format!("/tmp/{label}.png")),
                },
                label: SharedString::from(label.to_string()),
                alt: None,
                authored_width_px: None,
                authored_height_px: None,
            },
            pending,
        };

        assert!(build_ready_viewed_images_gallery(&[]).is_none());
        assert!(
            build_ready_viewed_images_gallery(&[
                make_item("pending-1", true),
                make_item("pending-2", true),
            ])
            .is_none()
        );

        let mixed = [
            make_item("pending-a", true),
            make_item("ready-1", false),
            make_item("pending-b", true),
            make_item("ready-2", false),
        ];

        let gallery = build_ready_viewed_images_gallery(&mixed).expect("ready images present");
        let labels: Vec<&str> = gallery.iter().map(|entry| entry.label.as_ref()).collect();

        assert_eq!(labels, vec!["ready-1", "ready-2"]);
    }
}
