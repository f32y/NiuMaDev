use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::str::from_utf8;

use gpui::{ClipboardEntry, ClipboardItem, Image};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat as RasterImageFormat};
use nmd_protocol::chat::{FileReference, FileReferenceKind};
use nmd_storage::blob_store::{
    MAX_IMAGE_BLOB_BYTES, normalize_image_media_type, sniff_image_media_type,
};

const MAX_RAW_IMAGE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TRANSCODE_EDGE_PX: u32 = 2048;
const DOWNSCALE_EDGES_PX: [u32; 2] = [1536, 1024];
const JPEG_FALLBACK_QUALITY: u8 = 88;

#[derive(Debug)]
pub(crate) enum ClipboardMediaAction {
    Paths(Vec<PathBuf>),
    Image(Image),
    None,
}

#[derive(Debug)]
pub(crate) struct PreparedImagePayload {
    pub(crate) bytes: Vec<u8>,
    pub(crate) media_type: &'static str,
    pub(crate) label: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PrepareImageError {
    TooLarge { label: String },
    Unsupported(String),
    Invalid(String),
}

#[derive(Debug)]
pub(crate) enum ExternalPathOutcome {
    Image(PreparedImagePayload),
    TooLarge { label: String },
    UnsupportedImage(String),
    FileOrDir { is_dir: bool },
    Error(String),
}

pub(crate) fn clipboard_has_attachable_media(item: &ClipboardItem) -> bool {
    item.entries.iter().any(|entry| match entry {
        ClipboardEntry::Image(_) => true,
        ClipboardEntry::ExternalPaths(paths) => !paths.paths().is_empty(),
        ClipboardEntry::String(_) => false,
    })
}

pub(crate) fn classify_clipboard_item(item: &ClipboardItem) -> ClipboardMediaAction {
    let mut paths = Vec::new();
    let mut seen: HashSet<&Path> = HashSet::new();

    for entry in &item.entries {
        if let ClipboardEntry::ExternalPaths(external) = entry {
            for path in external.paths() {
                if seen.insert(path.as_path()) {
                    paths.push(path.clone());
                }
            }
        }
    }

    if !paths.is_empty() {
        return ClipboardMediaAction::Paths(paths);
    }

    for entry in &item.entries {
        if let ClipboardEntry::Image(image) = entry {
            return ClipboardMediaAction::Image(image.clone());
        }
    }

    ClipboardMediaAction::None
}

pub(crate) fn prepare_image_bytes_for_attachment(
    bytes: Vec<u8>,
    declared_media_type: Option<&str>,
    label: String,
) -> Result<PreparedImagePayload, PrepareImageError> {
    if bytes.is_empty() {
        return Err(PrepareImageError::Invalid(
            "image attachment cannot be empty".to_string(),
        ));
    }

    let declared_is_svg = declared_media_type
        .is_some_and(|media_type| normalize_image_media_type(media_type) == "image/svg+xml");

    if declared_is_svg || looks_like_svg(&bytes) {
        return Err(PrepareImageError::Unsupported(
            "SVG images cannot be attached as raster images".to_string(),
        ));
    }

    if let Some(media_type) = sniff_image_media_type(&bytes)
        && bytes.len() <= MAX_IMAGE_BLOB_BYTES
    {
        return Ok(PreparedImagePayload {
            bytes,
            media_type,
            label,
        });
    }

    let decoded = decode_image_with_bmp_repair(&bytes).map_err(PrepareImageError::Invalid)?;

    encode_fitted_image(&decoded, label)
}

pub(crate) fn inspect_external_path(path: &Path) -> ExternalPathOutcome {
    let label = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("file")
        .to_string();

    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) => return ExternalPathOutcome::Error(err.to_string()),
    };

    if meta.is_dir() {
        return ExternalPathOutcome::FileOrDir { is_dir: true };
    }

    if !meta.is_file() {
        return ExternalPathOutcome::Error(format!("{label} is not a regular file"));
    }

    let mut header = [0u8; 64];

    let read_len = match File::open(path).and_then(|mut file| file.read(&mut header)) {
        Ok(n) => n,
        Err(err) => return ExternalPathOutcome::Error(err.to_string()),
    };

    let header_slice = &header[..read_len];
    let sniffed_web = sniff_image_media_type(header_slice);

    let convertible_raster =
        sniffed_web.is_none() && is_convertible_raster_file(path, header_slice);

    if sniffed_web.is_none() && !convertible_raster {
        return ExternalPathOutcome::FileOrDir { is_dir: false };
    }

    if meta.len() > MAX_RAW_IMAGE_FILE_BYTES {
        return ExternalPathOutcome::TooLarge { label };
    }

    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => return ExternalPathOutcome::Error(err.to_string()),
    };

    match prepare_image_bytes_for_attachment(bytes, sniffed_web, label) {
        Ok(prepared) => ExternalPathOutcome::Image(prepared),
        Err(PrepareImageError::TooLarge { label }) => ExternalPathOutcome::TooLarge { label },
        Err(PrepareImageError::Unsupported(detail)) => {
            ExternalPathOutcome::UnsupportedImage(detail)
        }
        Err(PrepareImageError::Invalid(detail)) => ExternalPathOutcome::Error(detail),
    }
}

pub(crate) fn fallback_file_reference(path: &Path, is_dir: bool) -> FileReference {
    let raw_path = path.to_string_lossy().to_string();

    let relative_path = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(&raw_path)
        .to_string();

    FileReference {
        relative_path,
        absolute_path: raw_path,
        kind: if is_dir {
            FileReferenceKind::Directory
        } else {
            FileReferenceKind::File
        },
    }
}

fn is_convertible_raster_file(path: &Path, header: &[u8]) -> bool {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return false;
    };

    let expected_format = match ext.to_ascii_lowercase().as_str() {
        "bmp" | "dib" => RasterImageFormat::Bmp,
        "tif" | "tiff" => RasterImageFormat::Tiff,
        "ico" => RasterImageFormat::Ico,
        "qoi" => RasterImageFormat::Qoi,
        "pbm" | "pgm" | "ppm" | "pnm" => RasterImageFormat::Pnm,
        "tga" => return !header.is_empty(),
        _ => return false,
    };

    image::guess_format(header).ok() == Some(expected_format)
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let prefix_len = bytes.len().min(512);

    let Ok(prefix) = from_utf8(&bytes[..prefix_len]) else {
        return false;
    };

    let trimmed = prefix.trim_start_matches('\u{feff}').trim_start();
    let lower = trimmed.to_ascii_lowercase();

    lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg"))
}

fn decode_image_with_bmp_repair(bytes: &[u8]) -> Result<DynamicImage, String> {
    match image::load_from_memory(bytes) {
        Ok(decoded) => Ok(decoded),
        Err(initial_err) => {
            if let Some(repaired) = repair_bmp_bitfields_offset(bytes)
                && let Ok(decoded) =
                    image::load_from_memory_with_format(&repaired, RasterImageFormat::Bmp)
            {
                return Ok(decoded);
            }

            Err(initial_err.to_string())
        }
    }
}

/// Repairs BMP headers whose pixel offset mistakenly adds extra bitfield bytes after a V2-V5 header.
fn repair_bmp_bitfields_offset(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 14 + 40 || &bytes[0..2] != b"BM" {
        return None;
    }

    let pixel_offset = u32::from_le_bytes(bytes[10..14].try_into().ok()?);
    let header_size = u32::from_le_bytes(bytes[14..18].try_into().ok()?);
    let bit_count = u16::from_le_bytes(bytes[28..30].try_into().ok()?);
    let compression = u32::from_le_bytes(bytes[30..34].try_into().ok()?);

    if header_size < 52 || bit_count <= 8 || (compression != 3 && compression != 6) {
        return None;
    }

    let expected_offset = 14u32.checked_add(header_size)?;

    if pixel_offset == expected_offset || (expected_offset as usize) >= bytes.len() {
        return None;
    }

    let mut repaired = bytes.to_vec();

    repaired[10..14].copy_from_slice(&expected_offset.to_le_bytes());

    Some(repaired)
}

fn encode_fitted_image(
    decoded: &DynamicImage,
    label: String,
) -> Result<PreparedImagePayload, PrepareImageError> {
    let primary = resize_within_edge(decoded, MAX_TRANSCODE_EDGE_PX);

    if let Ok(png) = encode_png(&primary)
        && png.len() <= MAX_IMAGE_BLOB_BYTES
    {
        return Ok(PreparedImagePayload {
            bytes: png,
            media_type: "image/png",
            label,
        });
    }

    for max_edge in DOWNSCALE_EDGES_PX {
        let candidate = resize_within_edge(decoded, max_edge);

        if let Ok(png) = encode_png(&candidate)
            && png.len() <= MAX_IMAGE_BLOB_BYTES
        {
            return Ok(PreparedImagePayload {
                bytes: png,
                media_type: "image/png",
                label,
            });
        }
    }

    if let Ok(jpeg) = encode_jpeg(&primary, JPEG_FALLBACK_QUALITY)
        && jpeg.len() <= MAX_IMAGE_BLOB_BYTES
    {
        return Ok(PreparedImagePayload {
            bytes: jpeg,
            media_type: "image/jpeg",
            label,
        });
    }

    Err(PrepareImageError::TooLarge { label })
}

fn resize_within_edge(image: &DynamicImage, max_edge: u32) -> DynamicImage {
    if image.width() <= max_edge && image.height() <= max_edge {
        return image.clone();
    }

    image.resize(max_edge, max_edge, FilterType::Triangle)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();

    image
        .write_to(&mut Cursor::new(&mut buf), RasterImageFormat::Png)
        .map_err(|err| err.to_string())?;

    Ok(buf)
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = image.to_rgb8();

    let mut buf = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut buf, quality);

    encoder.encode_image(&rgb).map_err(|err| err.to_string())?;

    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::path::PathBuf;

    use gpui::{ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Image, ImageFormat};
    use image::{ImageBuffer, ImageFormat as RasterImageFormat, Rgba};
    use nmd_storage::blob_store::{MAX_IMAGE_BLOB_BYTES, sniff_image_media_type};
    use tempfile::tempdir;

    use super::{
        ClipboardMediaAction, ExternalPathOutcome, PrepareImageError, classify_clipboard_item,
        clipboard_has_attachable_media, inspect_external_path, prepare_image_bytes_for_attachment,
    };

    fn encode_test_image(width: u32, height: u32, format: RasterImageFormat) -> Vec<u8> {
        let img = ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([
                ((x * 17) % 256) as u8,
                ((y * 31) % 256) as u8,
                (((x + y) * 13) % 256) as u8,
                255,
            ])
        });

        let mut bytes = Vec::new();

        img.write_to(&mut Cursor::new(&mut bytes), format)
            .expect("test image should encode");

        bytes
    }

    #[test]
    fn classify_prefers_external_paths_and_deduplicates() {
        let a = PathBuf::from("/tmp/shot.png");
        let b = PathBuf::from("/tmp/notes.rs");

        let item = ClipboardItem {
            entries: vec![
                ClipboardEntry::String(ClipboardString::new("shot.png".to_string())),
                ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, vec![0x42, 0x4d])),
                ClipboardEntry::ExternalPaths(ExternalPaths(
                    vec![a.clone(), b.clone(), a.clone()].into(),
                )),
            ],
        };

        match classify_clipboard_item(&item) {
            ClipboardMediaAction::Paths(paths) => assert_eq!(paths, vec![a, b]),
            other => panic!("expected Paths, got {other:?}"),
        }
    }

    #[test]
    fn classify_falls_back_to_image_and_ignores_plain_text() {
        let img_item = ClipboardItem {
            entries: vec![
                ClipboardEntry::String(ClipboardString::new("caption".to_string())),
                ClipboardEntry::Image(Image::from_bytes(ImageFormat::Png, vec![1, 2, 3])),
            ],
        };

        assert!(matches!(
            classify_clipboard_item(&img_item),
            ClipboardMediaAction::Image(img) if img.format == ImageFormat::Png
        ));

        let text_only = ClipboardItem::new_string("hello".to_string());

        assert!(matches!(
            classify_clipboard_item(&text_only),
            ClipboardMediaAction::None
        ));
    }

    #[test]
    fn prepare_passthroughs_valid_web_png() {
        let png = encode_test_image(8, 8, RasterImageFormat::Png);

        let prepared = prepare_image_bytes_for_attachment(
            png.clone(),
            Some("image/png"),
            "shot.png".to_string(),
        )
        .expect("valid PNG should pass through");

        assert_eq!(prepared.media_type, "image/png");
        assert_eq!(prepared.bytes, png);
    }

    #[test]
    fn prepare_transcodes_bmp_and_tiff_to_png() {
        let bmp = encode_test_image(12, 10, RasterImageFormat::Bmp);

        let prepared_bmp = prepare_image_bytes_for_attachment(
            bmp,
            Some("image/bmp"),
            "clipboard-image".to_string(),
        )
        .expect("BMP should transcode to PNG");

        assert_eq!(prepared_bmp.media_type, "image/png");
        assert_eq!(
            sniff_image_media_type(&prepared_bmp.bytes),
            Some("image/png")
        );

        let tiff = encode_test_image(10, 12, RasterImageFormat::Tiff);

        let prepared_tiff = prepare_image_bytes_for_attachment(
            tiff,
            Some("image/tiff"),
            "clipboard-image".to_string(),
        )
        .expect("TIFF should transcode to PNG");

        assert_eq!(prepared_tiff.media_type, "image/png");
        assert_eq!(
            sniff_image_media_type(&prepared_tiff.bytes),
            Some("image/png")
        );
    }

    #[test]
    fn prepare_repairs_v5_bmp_with_extra_bitfields_offset() {
        let mut bmp = vec![0u8; 14 + 124 + 4];

        let bmp_len = bmp.len() as u32;

        bmp[0..2].copy_from_slice(b"BM");
        bmp[2..6].copy_from_slice(&bmp_len.to_le_bytes());
        // Simulate buggy +12 bitfields offset on top of BITMAPV5HEADER (124 bytes).
        bmp[10..14].copy_from_slice(&(14u32 + 124 + 12).to_le_bytes());
        bmp[14..18].copy_from_slice(&124u32.to_le_bytes());
        bmp[18..22].copy_from_slice(&1i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&1i32.to_le_bytes());
        bmp[26..28].copy_from_slice(&1u16.to_le_bytes());
        bmp[28..30].copy_from_slice(&32u16.to_le_bytes());
        bmp[30..34].copy_from_slice(&3u32.to_le_bytes());
        bmp[34..38].copy_from_slice(&4u32.to_le_bytes());
        bmp[54..58].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        bmp[58..62].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        bmp[62..66].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        bmp[66..70].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        bmp[138..142].copy_from_slice(&[0x33, 0x22, 0x11, 0xFF]);

        let prepared = prepare_image_bytes_for_attachment(
            bmp,
            Some("image/bmp"),
            "clipboard-image".to_string(),
        )
        .expect("repaired V5 BMP should transcode cleanly");

        assert_eq!(prepared.media_type, "image/png");

        let decoded = image::load_from_memory(&prepared.bytes)
            .expect("encoded PNG should decode")
            .to_rgba8();

        assert_eq!(decoded.dimensions(), (1, 1));
        assert_eq!(decoded.get_pixel(0, 0).0, [0x11, 0x22, 0x33, 0xFF]);
    }

    #[test]
    fn prepare_downscales_oversized_bmp_under_limit() {
        let large_bmp = encode_test_image(2600, 1200, RasterImageFormat::Bmp);

        assert!(large_bmp.len() > MAX_IMAGE_BLOB_BYTES);

        let prepared = prepare_image_bytes_for_attachment(
            large_bmp,
            Some("image/bmp"),
            "large.bmp".to_string(),
        )
        .expect("oversized BMP should downscale and transcode");

        assert!(prepared.bytes.len() <= MAX_IMAGE_BLOB_BYTES);

        let decoded = image::load_from_memory(&prepared.bytes).expect("output should decode");

        assert!(decoded.width() <= 2048 && decoded.height() <= 2048);
    }

    #[test]
    fn prepare_rejects_svg_and_corrupt_bytes() {
        let svg_err = prepare_image_bytes_for_attachment(
            b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>".to_vec(),
            Some("image/svg+xml"),
            "icon.svg".to_string(),
        )
        .expect_err("SVG should be rejected as raster attachment");

        assert!(matches!(svg_err, PrepareImageError::Unsupported(_)));

        let corrupt_err = prepare_image_bytes_for_attachment(
            b"not-a-valid-image".to_vec(),
            Some("image/bmp"),
            "bad.bmp".to_string(),
        )
        .expect_err("corrupt bytes should return error");

        assert!(matches!(corrupt_err, PrepareImageError::Invalid(_)));
    }

    #[test]
    fn inspect_external_path_classifies_raster_svg_text_and_dirs() {
        let dir = tempdir().expect("tempdir");

        let bmp_path = dir.path().join("shot.bmp");

        fs::write(&bmp_path, encode_test_image(4, 4, RasterImageFormat::Bmp)).unwrap();

        let svg_path = dir.path().join("diagram.svg");

        fs::write(&svg_path, "<svg></svg>").unwrap();

        let bm_text_path = dir.path().join("notes.txt");

        fs::write(&bm_text_path, "BM25 ranking notes").unwrap();

        let sub_dir = dir.path().join("folder");

        fs::create_dir(&sub_dir).unwrap();

        assert!(matches!(
            inspect_external_path(&bmp_path),
            ExternalPathOutcome::Image(payload) if payload.media_type == "image/png"
        ));
        assert!(matches!(
            inspect_external_path(&svg_path),
            ExternalPathOutcome::FileOrDir { is_dir: false }
        ));
        assert!(matches!(
            inspect_external_path(&bm_text_path),
            ExternalPathOutcome::FileOrDir { is_dir: false }
        ));
        assert!(matches!(
            inspect_external_path(&sub_dir),
            ExternalPathOutcome::FileOrDir { is_dir: true }
        ));
    }

    #[test]
    fn clipboard_media_detection_ignores_plain_text() {
        let item = ClipboardItem::new_string("C:\\tmp\\shot.png".to_string());

        assert!(!clipboard_has_attachable_media(&item));
    }

    #[test]
    fn clipboard_media_detection_accepts_images_with_or_without_text() {
        let image_only = ClipboardItem {
            entries: vec![ClipboardEntry::Image(Image::from_bytes(
                ImageFormat::Png,
                vec![1, 2, 3, 4],
            ))],
        };

        assert!(clipboard_has_attachable_media(&image_only));

        let image_and_text = ClipboardItem {
            entries: vec![
                ClipboardEntry::String(ClipboardString::new(
                    "https://example.com/a.png".to_string(),
                )),
                ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, vec![0x42, 0x4d])),
            ],
        };

        assert!(clipboard_has_attachable_media(&image_and_text));
    }

    #[test]
    fn clipboard_media_detection_accepts_non_empty_paths_even_with_text() {
        let paths_and_text = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(ExternalPaths(
                    vec![PathBuf::from("/tmp/example.png")].into(),
                )),
                ClipboardEntry::String(ClipboardString::new("/tmp/example.png".to_string())),
            ],
        };

        assert!(clipboard_has_attachable_media(&paths_and_text));

        let empty_paths_and_text = ClipboardItem {
            entries: vec![
                ClipboardEntry::ExternalPaths(ExternalPaths(Vec::new().into())),
                ClipboardEntry::String(ClipboardString::new("fallback text".to_string())),
            ],
        };

        assert!(!clipboard_has_attachable_media(&empty_paths_and_text));
    }
}
