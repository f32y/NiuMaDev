//! Embedded `vscode-icons` file & folder icon resolver and verbatim compressed SVG store.
//!
//! Upstream SVGs from `vscode-icons/vscode-icons` are stored byte-for-byte unmodified inside
//! block-deflated chunks (`data/vscode-icons.pack`) and resolved via sorted static lookup tables
//! with zero heap allocations on common paths and zero locks.

pub use crate::generated::{UPSTREAM_COMMIT, UPSTREAM_VERSION};

#[allow(dead_code)]
mod generated;

use std::io::Read;
use std::str;

use flate2::read::DeflateDecoder;

use crate::generated::{
    BLOCKS, DEFAULT_FILE_ICON, DEFAULT_FOLDER_CLOSED_ICON, DEFAULT_FOLDER_OPENED_ICON,
    EXACT_FILE_EXTENSIONS, EXACT_FILE_NAMES, EXACT_FOLDER_NAMES, FILE_EXTENSIONS, FILE_NAMES,
    FOLDER_NAMES, FOLDERS, ICONS, PACK_BYTES, SVG_BLOBS,
};

/// Stack buffer size for zero-allocation ASCII lowercase folding during path lookup.
const STACK_LOWER_CAP: usize = 128;

/// Lightweight `Copy` handle identifying a resolved file or folder icon (dark + optional light pair).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileIconId(u16);

/// Lightweight `Copy` handle identifying a concrete deduplicated SVG asset inside the pack.
///
/// Icons without a distinct light-theme variant map both `is_light = false` and `is_light = true`
/// to the same [`SvgIconId`], allowing render caches to share one rasterized texture across themes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SvgIconId(u16);

impl FileIconId {
    pub const DEFAULT_FILE: Self = Self(DEFAULT_FILE_ICON);

    pub const DEFAULT_FOLDER: Self = Self(DEFAULT_FOLDER_CLOSED_ICON);

    pub const DEFAULT_FOLDER_OPENED: Self = Self(DEFAULT_FOLDER_OPENED_ICON);

    /// Resolves a file path into its [`FileIconId`] using `vscode-icons` precedence:
    /// exact filename -> compound extensions (longest first) -> single extension -> default file.
    pub fn from_file_path(path: &str) -> Self {
        let Some(name) = extract_basename(path) else {
            return Self::DEFAULT_FILE;
        };

        if let Some(id) = lookup_exact(EXACT_FILE_NAMES, name) {
            return Self(id);
        }

        if let Some(id) = lookup_lower(FILE_NAMES, name) {
            return Self(id);
        }

        // Check compound extensions from longest to shortest (e.g. `foo.spec.ts` -> `spec.ts`, `ts`).
        // Also handles leading-dot files like `.eslintrc.json` -> `eslintrc.json`, `json`.
        let mut search_from = 0;

        while let Some(rel_dot) = name[search_from..].find('.') {
            let ext_start = search_from + rel_dot + 1;

            if ext_start < name.len() {
                let ext = &name[ext_start..];

                if let Some(id) = lookup_exact(EXACT_FILE_EXTENSIONS, ext) {
                    return Self(id);
                }

                if let Some(id) = lookup_lower(FILE_EXTENSIONS, ext) {
                    return Self(id);
                }
            }

            search_from = ext_start;
        }

        Self::DEFAULT_FILE
    }

    /// Resolves a directory path into its [`FileIconId`] (closed or expanded state).
    pub fn from_folder_path(path: &str, is_open: bool) -> Self {
        let Some(name) = extract_basename(path) else {
            return if is_open {
                Self::DEFAULT_FOLDER_OPENED
            } else {
                Self::DEFAULT_FOLDER
            };
        };

        let folder_idx =
            lookup_exact(EXACT_FOLDER_NAMES, name).or_else(|| lookup_lower(FOLDER_NAMES, name));

        if let Some(idx) = folder_idx
            && let Some(folder) = FOLDERS.get(idx as usize)
        {
            return Self(if is_open {
                folder.opened_icon
            } else {
                folder.closed_icon
            });
        }

        if is_open {
            Self::DEFAULT_FOLDER_OPENED
        } else {
            Self::DEFAULT_FOLDER
        }
    }

    /// Resolves either a file or directory path into its [`FileIconId`].
    pub fn from_path(path: &str, is_dir: bool, is_open: bool) -> Self {
        if is_dir {
            Self::from_folder_path(path, is_open)
        } else {
            Self::from_file_path(path)
        }
    }

    /// Returns true if this icon is a folder icon (default or named).
    pub fn is_folder(self) -> bool {
        self.icon_name(false).starts_with("folder_type_")
            || self.icon_name(false).starts_with("default_folder")
    }

    /// Resolves this icon into its concrete deduplicated [`SvgIconId`] for the given theme mode.
    pub fn svg_id(self, is_light: bool) -> SvgIconId {
        let entry = ICONS
            .get(self.0 as usize)
            .copied()
            .unwrap_or(ICONS[DEFAULT_FILE_ICON as usize]);

        SvgIconId(if is_light {
            entry.light_svg
        } else {
            entry.dark_svg
        })
    }

    /// Returns the upstream SVG filename (e.g. `"file_type_rust.svg"` or `"file_type_light_rust.svg"`).
    pub fn icon_name(self, is_light: bool) -> &'static str {
        self.svg_id(is_light).name()
    }
}

impl SvgIconId {
    /// Returns the upstream SVG filename (e.g. `"file_type_rust.svg"`).
    pub fn name(self) -> &'static str {
        SVG_BLOBS
            .get(self.0 as usize)
            .map_or("default_file.svg", |blob| blob.name)
    }

    /// Returns the total number of deduplicated SVG assets embedded in the pack.
    pub fn total_count() -> usize {
        SVG_BLOBS.len()
    }

    /// Iterates over every embedded [`SvgIconId`] in deterministic order.
    pub fn all() -> impl Iterator<Item = Self> {
        (0..SVG_BLOBS.len()).map(|idx| Self(idx as u16))
    }

    /// Decompresses the single ~64 KiB deflate block containing this SVG and returns
    /// its verbatim upstream bytes.
    pub fn load_svg_bytes(self) -> Vec<u8> {
        let Some(blob) = SVG_BLOBS.get(self.0 as usize) else {
            return Vec::new();
        };

        let Some(block) = BLOCKS.get(blob.block_idx as usize) else {
            return Vec::new();
        };

        let comp_start = block.comp_offset as usize;
        let comp_end = comp_start.saturating_add(block.comp_len as usize);

        let Some(compressed) = PACK_BYTES.get(comp_start..comp_end) else {
            return Vec::new();
        };

        let mut raw_block = Vec::with_capacity(block.raw_len as usize);
        let mut decoder = DeflateDecoder::new(compressed);

        if decoder.read_to_end(&mut raw_block).is_err() {
            return Vec::new();
        }

        let start = blob.offset as usize;
        let end = start.saturating_add(blob.len as usize);

        raw_block
            .get(start..end)
            .map(ToOwned::to_owned)
            .unwrap_or_default()
    }
}

fn extract_basename(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return None;
    }

    // Strip URL query/fragment suffixes if a `file://` URI or line anchor is passed.
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let without_trailing = without_query.trim_end_matches(['/', '\\']);

    if without_trailing.is_empty() {
        return None;
    }

    let segment = without_trailing
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(without_trailing);

    if segment.is_empty() || segment == "." || segment == ".." {
        return None;
    }

    // Reject bare Windows drive root like `C:`.
    let bytes = segment.as_bytes();

    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }

    Some(segment)
}

fn lookup_exact(table: &[(&str, u16)], key: &str) -> Option<u16> {
    if table.is_empty() {
        return None;
    }

    table
        .binary_search_by_key(&key, |&(entry_key, _)| entry_key)
        .ok()
        .map(|idx| table[idx].1)
}

fn lookup_lower(table: &[(&str, u16)], key: &str) -> Option<u16> {
    if table.is_empty() {
        return None;
    }

    let bytes = key.as_bytes();

    if !bytes.iter().any(u8::is_ascii_uppercase) {
        return lookup_exact(table, key);
    }

    if bytes.len() <= STACK_LOWER_CAP {
        let mut buf = [0u8; STACK_LOWER_CAP];

        for (dst, &src) in buf[..bytes.len()].iter_mut().zip(bytes) {
            *dst = src.to_ascii_lowercase();
        }

        // SAFETY: `to_ascii_lowercase` only transforms ASCII bytes (`0x41..=0x5A` -> `0x61..=0x7A`),
        // preserving valid UTF-8 sequences verbatim.
        let lowered = str::from_utf8(&buf[..bytes.len()]).ok()?;

        return lookup_exact(table, lowered);
    }

    let lowered = key.to_ascii_lowercase();

    lookup_exact(table, &lowered)
}

#[cfg(test)]
mod tests {
    use resvg::usvg;

    use super::*;

    #[test]
    fn resolves_common_filenames_compound_extensions_and_fallbacks() {
        assert_eq!(
            FileIconId::from_file_path("Cargo.toml").icon_name(false),
            "file_type_cargo.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("C:\\Projects\\Demo\\Cargo.lock").icon_name(false),
            "file_type_cargo.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("src/main.rs").icon_name(false),
            "file_type_rust.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("src/main.rs").icon_name(true),
            "file_type_light_rust.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("SRC/MAIN.RS").icon_name(false),
            "file_type_rust.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("types/index.d.ts").icon_name(false),
            "file_type_typescriptdef.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("app/Button.test.tsx").icon_name(false),
            "file_type_testts.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("Dockerfile").icon_name(false),
            "file_type_docker.svg"
        );
        assert_eq!(
            FileIconId::from_file_path(".gitignore").icon_name(false),
            "file_type_git.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("Makefile").icon_name(false),
            "file_type_gnu.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("native/engine.cc").icon_name(false),
            "file_type_cpp.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("pages/index.htm").icon_name(false),
            "file_type_html.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("scripts/run.cmd").icon_name(false),
            "file_type_bat.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("unknown.definitely_not_an_ext").icon_name(false),
            "default_file.svg"
        );
        assert_eq!(
            FileIconId::from_file_path("").icon_name(false),
            "default_file.svg"
        );
    }

    #[test]
    fn resolves_folders_and_theme_deduplication() {
        assert_eq!(
            FileIconId::from_folder_path("crates/chat_ui/src", false).icon_name(false),
            "folder_type_src.svg"
        );
        assert_eq!(
            FileIconId::from_folder_path("crates/chat_ui/src/", true).icon_name(false),
            "folder_type_src_opened.svg"
        );
        assert_eq!(
            FileIconId::from_folder_path("crates", false).icon_name(false),
            "folder_type_cargo.svg"
        );
        assert_eq!(
            FileIconId::from_folder_path("random_unmapped_dir", false).icon_name(false),
            "default_folder.svg"
        );
        assert_eq!(
            FileIconId::from_folder_path("random_unmapped_dir", true).icon_name(false),
            "default_folder_opened.svg"
        );

        // Icons without a light variant deduplicate to the same `SvgIconId`.
        let ts_icon = FileIconId::from_file_path("index.ts");

        assert_eq!(ts_icon.svg_id(false), ts_icon.svg_id(true));

        // Icons with a light variant resolve distinct `SvgIconId`s.
        let rust_icon = FileIconId::from_file_path("main.rs");

        assert_ne!(rust_icon.svg_id(false), rust_icon.svg_id(true));
    }

    #[test]
    fn all_embedded_svgs_decompress_and_parse_with_resvg() {
        let options = usvg::Options::default();

        let mut count = 0usize;
        let mut non_square = Vec::new();

        for svg_id in SvgIconId::all() {
            let bytes = svg_id.load_svg_bytes();

            assert!(!bytes.is_empty(), "empty svg bytes for {}", svg_id.name());

            let tree = usvg::Tree::from_data(&bytes, &options)
                .unwrap_or_else(|err| panic!("usvg failed to parse {}: {err}", svg_id.name()));

            let size = tree.size();

            assert!(
                size.width() > 0.0 && size.height() > 0.0,
                "invalid svg size for {}: {}x{}",
                svg_id.name(),
                size.width(),
                size.height()
            );

            let aspect = (size.width() / size.height()).max(size.height() / size.width());

            if aspect > 1.5 {
                non_square.push((svg_id.name(), size.width(), size.height()));
            }

            count += 1;
        }

        assert_eq!(count, SvgIconId::total_count());
        assert!(
            count > 1_000,
            "expected full vscode-icons pack, got {count}"
        );
        assert!(
            non_square.is_empty(),
            "unexpected extreme non-square icon aspect ratios: {non_square:?}"
        );
    }
}
