//! Asynchronous, bounded-memory image loading and decoding cache for transcript thumbnails,
//! inline message images, and full-resolution lightbox previews.
//!
//! All disk reads, decompression-bomb dimension checks, EXIF orientation fixes, Retina
//! downsampling, and RGBA-to-BGRA conversions run on GPUI's background executor. Render passes
//! perform strictly read-only cache peeks. Whenever entries are evicted or cleared, retired
//! `Arc<RenderImage>` handles are queued and dropped via `cx.drop_image(...)` so Metal sprite
//! atlas textures never leak.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::{env, fs, mem};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE as BASE64_URL_SAFE};
use gpui::{
    AnyElement, App, ClickEvent, FontWeight, Image as GpuiImage, ImageFormat as GpuiImageFormat,
    InteractiveElement, IntoElement, ObjectFit, ParentElement, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, SvgRenderer, WeakEntity, Window, div, img, px,
};
use image::imageops::{FilterType, resize};
use image::{DynamicImage, Frame, ImageDecoder, ImageFormat, ImageReader};
use nmt_protocol::chat::BlobRef;
use nmt_protocol::id::BlobId;
use nmt_ui::{ActiveTheme, Icon, IconName, tooltip_text, tr};
use parking_lot::Mutex;
use smallvec::SmallVec;

pub const MAX_IMAGE_CACHE_ENTRIES: usize = 64;
pub const MAX_IMAGE_CACHE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_QUEUED_IMAGE_DECODES: usize = 32;
pub const MAX_IMAGE_EDGE_PX: u32 = 8192;
pub const MAX_IMAGE_TOTAL_PIXELS: u64 = 36_000_000;
pub const MAX_LOCAL_IMAGE_FILE_BYTES: u64 = 20 * 1024 * 1024;

pub const THUMBNAIL_MAX_EDGE_PX: u32 = 512;
pub const INLINE_MAX_EDGE_PX: u32 = 1440;
pub const FULL_LIGHTBOX_MAX_EDGE_PX: u32 = 4096;

/// Identifies the origin of an image displayed in the chat transcript or lightbox.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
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
    },
}

impl ImageSourceRef {
    pub fn from_blob_ref(blob: &BlobRef) -> Self {
        Self::Blob {
            blob_id: blob.blob_id.clone(),
            media_type: SharedString::from(blob.media_type.clone()),
            byte_length: blob.byte_length,
        }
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
        }
    }

    pub fn declared_byte_length(&self) -> Option<u64> {
        match self {
            Self::Blob { byte_length, .. } if *byte_length > 0 => Some(*byte_length),
            _ => None,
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
}

impl ImageGalleryItem {
    pub fn from_blob_ref(blob: &BlobRef) -> Self {
        let source = ImageSourceRef::from_blob_ref(blob);
        let label = source.display_label();

        Self {
            source,
            label,
            alt: None,
        }
    }

    pub fn from_source(source: ImageSourceRef, alt: Option<SharedString>) -> Self {
        let label = alt
            .as_ref()
            .filter(|text| !text.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| source.display_label());

        Self { source, label, alt }
    }
}

/// Payload emitted when the user clicks an image in the transcript to open the lightbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageLightboxRequest {
    pub images: Vec<ImageGalleryItem>,
    pub initial_index: usize,
}

pub type ImageOpenHandler = Rc<dyn Fn(ImageLightboxRequest, &mut Window, &mut App)>;

/// Raw bytes resolved for an `ImageSourceRef` by the app-provided loader.
#[derive(Clone, Debug)]
pub struct LoadedImageBytes {
    pub bytes: Vec<u8>,
    pub media_type: Option<String>,
    pub reveal_path: Option<PathBuf>,
}

/// Callback supplied by `nmt_app` to load blob or local image bytes off the UI thread.
pub type ImageByteLoader =
    Arc<dyn Fn(&ImageSourceRef) -> Result<LoadedImageBytes, String> + Send + Sync>;

/// Decoded image texture and metadata stored in the bounded LRU cache.
#[derive(Clone)]
pub struct DecodedImageAsset {
    pub render_image: Arc<RenderImage>,
    pub natural_width: u32,
    pub natural_height: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub byte_length: u64,
    pub media_type: SharedString,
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

/// Pending asynchronous decode request collected during render and dispatched afterward.
#[derive(Clone)]
pub struct ImageDecodeRequest {
    pub key: ImageCacheKey,
    pub source: ImageSourceRef,
    pub tier: ImageLoadTier,
}

/// Classification of a Markdown `![alt](src)` target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownImageTarget {
    Local(ImageSourceRef),
    ExternalUrl(SharedString),
}

struct ImageCacheState {
    entries: HashMap<ImageCacheKey, ImageCacheEntry>,
    order: VecDeque<ImageCacheKey>,
    total_gpu_bytes: usize,
    in_flight: HashSet<ImageCacheKey>,
    pending_gpu_drops: Vec<Arc<RenderImage>>,
}

impl ImageCacheState {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_gpu_bytes: 0,
            in_flight: HashSet::new(),
            pending_gpu_drops: Vec::new(),
        }
    }

    fn peek(&self, key: &ImageCacheKey) -> Option<ImageCacheEntry> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: ImageCacheKey, entry: ImageCacheEntry) {
        let entry_bytes = entry.estimated_gpu_bytes();

        if let Some(previous) = self.entries.insert(key, entry) {
            self.total_gpu_bytes = self
                .total_gpu_bytes
                .saturating_sub(previous.estimated_gpu_bytes());

            if let ImageCacheEntry::Ready(asset) = previous {
                self.pending_gpu_drops.push(asset.render_image);
            }

            if let Some(pos) = self.order.iter().position(|existing| existing == &key) {
                self.order.remove(pos);
            }
        }

        self.order.push_back(key);

        self.total_gpu_bytes = self.total_gpu_bytes.saturating_add(entry_bytes);

        while (self.entries.len() > MAX_IMAGE_CACHE_ENTRIES
            || self.total_gpu_bytes > MAX_IMAGE_CACHE_BYTES)
            && self.order.len() > 1
        {
            if let Some(oldest) = self.order.pop_front()
                && let Some(removed) = self.entries.remove(&oldest)
            {
                self.total_gpu_bytes = self
                    .total_gpu_bytes
                    .saturating_sub(removed.estimated_gpu_bytes());

                if let ImageCacheEntry::Ready(asset) = removed {
                    self.pending_gpu_drops.push(asset.render_image);
                }
            }
        }
    }

    fn clear(&mut self) {
        for (_, entry) in self.entries.drain() {
            if let ImageCacheEntry::Ready(asset) = entry {
                self.pending_gpu_drops.push(asset.render_image);
            }
        }

        self.order.clear();

        self.total_gpu_bytes = 0;

        self.in_flight.clear();
    }

    fn take_pending_gpu_drops(&mut self) -> Vec<Arc<RenderImage>> {
        mem::take(&mut self.pending_gpu_drops)
    }
}

static IMAGE_CACHE: LazyLock<Mutex<ImageCacheState>> =
    LazyLock::new(|| Mutex::new(ImageCacheState::new()));

pub fn compute_image_cache_key(source: &ImageSourceRef, tier: ImageLoadTier) -> ImageCacheKey {
    let mut sip = DefaultHasher::new();

    source.hash(&mut sip);

    let (tag, raw): (u8, &[u8]) = match source {
        ImageSourceRef::Blob { blob_id, .. } => (1, blob_id.as_str().as_bytes()),
        ImageSourceRef::LocalFile { path } => (2, path.as_bytes()),
        ImageSourceRef::DataUri { uri } => (3, uri.as_bytes()),
    };

    let mut fnv: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(tag);

    for byte in raw {
        fnv ^= u64::from(*byte);
        fnv = fnv.wrapping_mul(0x0100_0000_01b3);
    }

    ImageCacheKey {
        sip_hash: sip.finish(),
        fnv_hash: fnv,
        len: raw.len(),
        tier,
    }
}

pub fn image_cache_stats() -> ImageCacheStats {
    let cache = IMAGE_CACHE.lock();

    ImageCacheStats {
        entries: cache.entries.len(),
        total_gpu_bytes: cache.total_gpu_bytes,
        in_flight: cache.in_flight.len(),
        pending_gpu_drops: cache.pending_gpu_drops.len(),
    }
}

/// Drains any evicted `Arc<RenderImage>` handles from the image cache and releases their GPU
/// atlas textures through GPUI.
pub fn flush_pending_image_gpu_drops(cx: &mut App) {
    let retired = IMAGE_CACHE.lock().take_pending_gpu_drops();

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Clears the transcript image cache and drops all cached GPU atlas textures.
pub fn clear_image_cache(cx: &mut App) {
    let retired = {
        let mut cache = IMAGE_CACHE.lock();

        cache.clear();

        cache.take_pending_gpu_drops()
    };

    for render_image in retired {
        cx.drop_image(render_image, None);
    }
}

/// Test-only cache reset when no GPUI `App` context is available.
#[cfg(test)]
pub fn clear_image_cache_without_app() {
    let mut cache = IMAGE_CACHE.lock();

    cache.clear();

    let _ = cache.take_pending_gpu_drops();
}

/// Read-only cache lookup used during `render()`. On cache miss, pushes an `ImageDecodeRequest`
/// into `pending` without mutating LRU state or performing any I/O.
pub fn peek_or_queue_image(
    source: &ImageSourceRef,
    tier: ImageLoadTier,
    pending: &mut Vec<ImageDecodeRequest>,
) -> Option<ImageCacheEntry> {
    let key = compute_image_cache_key(source, tier);

    if let Some(entry) = IMAGE_CACHE.lock().peek(&key) {
        return Some(entry);
    }

    if pending.len() < MAX_QUEUED_IMAGE_DECODES && !pending.iter().any(|req| req.key == key) {
        pending.push(ImageDecodeRequest {
            key,
            source: source.clone(),
            tier,
        });
    }

    None
}

/// Dispatches deduplicated image decode jobs on GPUI's background executor and notifies `entity`
/// on the foreground thread once decoded textures are cached.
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

    {
        let mut cache = IMAGE_CACHE.lock();

        for req in requests {
            if cache.entries.contains_key(&req.key) || cache.in_flight.contains(&req.key) {
                continue;
            }

            if cache.in_flight.len() >= MAX_QUEUED_IMAGE_DECODES {
                break;
            }

            cache.in_flight.insert(req.key);
            to_run.push(req);
        }
    }

    if to_run.is_empty() {
        return;
    }

    let svg_renderer = cx.svg_renderer();
    let bg_executor = cx.background_executor().clone();

    cx.spawn(async move |cx| {
        let mut decoded_batch = Vec::with_capacity(to_run.len());

        for req in to_run {
            let loader_clone = loader.clone();
            let svg_clone = svg_renderer.clone();
            let source_clone = req.source.clone();
            let tier = req.tier;

            let entry = bg_executor
                .spawn(async move {
                    load_and_decode_image(&source_clone, tier, loader_clone.as_ref(), &svg_clone)
                })
                .await;

            decoded_batch.push((req.key, entry));
        }

        let retired = {
            let mut cache = IMAGE_CACHE.lock();

            for (key, entry) in decoded_batch {
                cache.in_flight.remove(&key);
                cache.insert(key, entry);
            }

            cache.take_pending_gpu_drops()
        };

        cx.update(|cx| {
            for render_image in retired {
                cx.drop_image(render_image, None);
            }

            let _ = entity.update(cx, |_view, cx| {
                cx.notify();
            });
        });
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
    let home = resolve_home_dir();

    classify_markdown_image_src_with_home(raw_src, workspace_root, home.as_deref())
}

fn classify_markdown_image_src_with_home(
    raw_src: &str,
    workspace_root: Option<&str>,
    home_dir: Option<&str>,
) -> Option<MarkdownImageTarget> {
    let trimmed = raw_src.trim();

    if trimmed.is_empty() {
        return None;
    }

    let lower = trimmed.to_ascii_lowercase();

    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(MarkdownImageTarget::ExternalUrl(SharedString::from(
            trimmed.to_string(),
        )));
    }

    if lower.starts_with("data:image/") {
        return Some(MarkdownImageTarget::Local(ImageSourceRef::DataUri {
            uri: SharedString::from(trimmed.to_string()),
        }));
    }

    if lower.starts_with("file://") {
        let file_path = parse_file_url_to_path(trimmed)?;

        return Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
            path: SharedString::from(file_path),
        }));
    }

    let clean = strip_query_and_fragment(trimmed).trim();

    if clean.is_empty() || has_non_drive_uri_scheme(clean) {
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

        let home = home_dir?.trim();

        if home.is_empty() {
            return None;
        }

        let joined = join_local_path(home, rel_home);

        return Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
            path: SharedString::from(joined),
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

fn resolve_home_dir() -> Option<String> {
    if let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(home.to_string_lossy().into_owned());
    }

    if let Some(profile) = env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(profile.to_string_lossy().into_owned());
    }

    let drive = env::var_os("HOMEDRIVE").filter(|v| !v.is_empty())?;
    let path = env::var_os("HOMEPATH").filter(|v| !v.is_empty())?;

    Some(format!(
        "{}{}",
        drive.to_string_lossy(),
        path.to_string_lossy()
    ))
}

fn is_windows_drive_path(path: &str) -> bool {
    let bytes = path.as_bytes();

    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'/' | b'\\')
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

/// Default local-file reader used by `nmt_app` when constructing its `ImageByteLoader`.
pub fn read_local_image_file(path: &Path) -> Result<LoadedImageBytes, String> {
    let meta = fs::metadata(path).map_err(|err| format!("Could not read file: {err}"))?;

    if !meta.is_file() {
        return Err("Target path is not a regular file".to_string());
    }

    if meta.len() > MAX_LOCAL_IMAGE_FILE_BYTES {
        return Err(format!(
            "Image exceeds {} MiB size limit",
            MAX_LOCAL_IMAGE_FILE_BYTES / (1024 * 1024)
        ));
    }

    let bytes = fs::read(path).map_err(|err| format!("Could not read image: {err}"))?;

    let media_type = detect_media_type_from_bytes_and_path(&bytes, Some(path));

    Ok(LoadedImageBytes {
        bytes,
        media_type,
        reveal_path: Some(path.to_path_buf()),
    })
}

fn load_and_decode_image(
    source: &ImageSourceRef,
    tier: ImageLoadTier,
    loader: Option<&ImageByteLoader>,
    svg_renderer: &SvgRenderer,
) -> ImageCacheEntry {
    let loaded = match load_raw_image_bytes(source, loader) {
        Ok(loaded) => loaded,
        Err(message) => return ImageCacheEntry::Failed(SharedString::from(message)),
    };

    match decode_image_bytes_for_tier(
        &loaded.bytes,
        loaded.media_type.as_deref(),
        loaded.reveal_path,
        tier,
        svg_renderer,
    ) {
        Ok(asset) => ImageCacheEntry::Ready(asset),
        Err(message) => ImageCacheEntry::Failed(SharedString::from(message)),
    }
}

fn load_raw_image_bytes(
    source: &ImageSourceRef,
    loader: Option<&ImageByteLoader>,
) -> Result<LoadedImageBytes, String> {
    if let ImageSourceRef::DataUri { uri } = source {
        return decode_data_uri(uri);
    }

    if let Some(loader) = loader {
        return loader(source);
    }

    match source {
        ImageSourceRef::LocalFile { path } => read_local_image_file(Path::new(path.as_ref())),
        ImageSourceRef::Blob { .. } => Err("Blob store unavailable".to_string()),
        ImageSourceRef::DataUri { uri } => decode_data_uri(uri),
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

        let gpu_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);

        return Ok(DecodedImageAsset {
            render_image,
            natural_width: width,
            natural_height: height,
            display_width: width,
            display_height: height,
            byte_length,
            media_type: SharedString::from("image/svg+xml"),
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

    let display_width = rgba.width().max(1);
    let display_height = rgba.height().max(1);
    let gpu_bytes = rgba.len();
    let render_image = Arc::new(RenderImage::new(SmallVec::from_elem(Frame::new(rgba), 1)));

    let media_type = media_type_hint
        .filter(|mime| !mime.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| media_type_from_image_format(format).to_string());

    Ok(DecodedImageAsset {
        render_image,
        natural_width,
        natural_height,
        display_width,
        display_height,
        byte_length,
        media_type: SharedString::from(media_type),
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
    })
}

fn parse_file_url_to_path(raw: &str) -> Option<String> {
    let clean = strip_query_and_fragment(raw.trim());

    if clean.len() < 7 || !clean[..7].eq_ignore_ascii_case("file://") {
        return None;
    }

    let rest = &clean[7..];

    let without_host = if rest.len() >= 9
        && rest[..9].eq_ignore_ascii_case("localhost")
        && rest.as_bytes().get(9).is_none_or(|b| *b == b'/')
    {
        &rest[9..]
    } else {
        rest
    };

    if !without_host.starts_with('/') && !is_windows_drive_path(without_host) {
        return None;
    }

    let mut decoded = String::from_utf8(percent_decode_bytes(without_host)).ok()?;

    // Strip the leading slash before a Windows drive letter (`file:///C:/foo.png`).
    let bytes = decoded.as_bytes();

    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && bytes.get(3).is_none_or(|b| matches!(*b, b'/' | b'\\'))
    {
        decoded = decoded[1..].to_string();
    }

    if decoded.is_empty() {
        return None;
    }

    Some(decoded)
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let raw = input.as_bytes();

    let mut out = Vec::with_capacity(raw.len());
    let mut idx = 0;

    while idx < raw.len() {
        if raw[idx] == b'%'
            && idx + 2 < raw.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(raw[idx + 1]), hex_nibble(raw[idx + 2]))
        {
            out.push((hi << 4) | lo);

            idx += 3;

            continue;
        }

        out.push(raw[idx]);

        idx += 1;
    }

    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let sample_len = bytes.len().min(512);
    let prefix = String::from_utf8_lossy(&bytes[..sample_len]);
    let trimmed = prefix.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');

    trimmed.starts_with("<svg") || (trimmed.starts_with("<?xml") && prefix.contains("<svg"))
}

fn detect_media_type_from_bytes_and_path(bytes: &[u8], path: Option<&Path>) -> Option<String> {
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
    } else {
        "img"
    }
}

/// Renders a horizontal strip of fixed-size (`88x88px`) rounded image thumbnails for user
/// message attachments and tool call image outputs, keeping row heights stable while decoding.
pub fn render_image_thumbnail_strip(
    id_prefix: &str,
    items: &[ImageGalleryItem],
    tile_size: f32,
    pending_images: &mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&ImageOpenHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border_hover = theme.border_strong;
    let gallery = items.to_vec();

    let mut strip = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .min_w_0();

    for (index, item) in items.iter().enumerate() {
        let cached = peek_or_queue_image(&item.source, ImageLoadTier::Thumbnail, pending_images);
        let tile_id = SharedString::from(format!("{id_prefix}-img-{index}"));
        let debug_id = tile_id.clone();

        let (inner, tooltip_label): (AnyElement, SharedString) = match cached {
            Some(ImageCacheEntry::Ready(asset)) => (
                img(Arc::clone(&asset.render_image))
                    .size_full()
                    .object_fit(ObjectFit::Cover)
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
            let gallery_for_click = gallery.clone();

            tile = tile.on_click(move |_event: &ClickEvent, window, cx| {
                cx.stop_propagation();

                handler(
                    ImageLightboxRequest {
                        images: gallery_for_click.clone(),
                        initial_index: index,
                    },
                    window,
                    cx,
                );
            });
        }

        strip = strip.child(tile);
    }

    strip.into_any_element()
}

/// Renders an inline image card (or gallery of cards) inside assistant responses and Markdown
/// image blocks, preserving natural aspect ratios up to `max_width x max_height`.
pub fn render_inline_image_gallery(
    id_prefix: &str,
    items: &[ImageGalleryItem],
    max_width: f32,
    max_height: f32,
    pending_images: &mut Vec<ImageDecodeRequest>,
    on_open_image: Option<&ImageOpenHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let border_hover = theme.border_strong;
    let gallery = items.to_vec();

    let mut container = div()
        .flex()
        .flex_wrap()
        .items_start()
        .gap(px(10.0))
        .w_full()
        .min_w_0();

    for (index, item) in items.iter().enumerate() {
        let cached = peek_or_queue_image(&item.source, ImageLoadTier::Inline, pending_images);
        let card_id = SharedString::from(format!("{id_prefix}-inline-img-{index}"));
        let debug_id = card_id.clone();

        let card: AnyElement = match cached {
            Some(ImageCacheEntry::Ready(asset)) => {
                let (w, h) = compute_inline_display_size(
                    asset.natural_width,
                    asset.natural_height,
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
                    let gallery_for_click = gallery.clone();

                    frame = frame.on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        handler(
                            ImageLightboxRequest {
                                images: gallery_for_click.clone(),
                                initial_index: index,
                            },
                            window,
                            cx,
                        );
                    });
                }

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
            Some(ImageCacheEntry::Failed(reason)) => div()
                .id(card_id)
                .debug_selector(move || debug_id.to_string())
                .flex()
                .items_center()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(9.0))
                .max_w(px(max_width))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_panel)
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
                )
                .into_any_element(),
            None => div()
                .id(card_id)
                .debug_selector(move || debug_id.to_string())
                .w(px(240.0_f32.min(max_width)))
                .h(px(160.0_f32.min(max_height)))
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
                .into_any_element(),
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
        assert_eq!(decoded.display_width, 512);
        assert_eq!(decoded.display_height, 256);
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
            classify_markdown_image_src("./docs/arch.png?v=2#dark", Some("C:\\Workspace\\App")),
            Some(MarkdownImageTarget::Local(ImageSourceRef::LocalFile {
                path: SharedString::from("C:\\Workspace\\App\\docs\\arch.png")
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

        {
            let mut cache = IMAGE_CACHE.lock();

            for idx in 0..(MAX_IMAGE_CACHE_ENTRIES + 6) {
                let source = ImageSourceRef::LocalFile {
                    path: SharedString::from(format!("/tmp/img-{idx}.png")),
                };

                let key = compute_image_cache_key(&source, ImageLoadTier::Thumbnail);

                cache.insert(key, ImageCacheEntry::Ready(asset.clone()));
            }
        }

        let stats = image_cache_stats();

        assert_eq!(stats.entries, MAX_IMAGE_CACHE_ENTRIES);
        assert_eq!(stats.pending_gpu_drops, 6);

        clear_image_cache_without_app();
    }
}
