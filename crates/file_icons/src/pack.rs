//! Zero-copy, zero-`unsafe` reader for the binary `vscode-icons.pack` archive.
//!
//! Layout (`NMDFIPK1`, little-endian):
//! - 128-byte fixed header with magic, default icon indices, and `(offset, count_or_len)` pairs
//! - Contiguous UTF-8 string pool (version, commit, SVG filenames, lookup keys)
//! - Fixed-width binary tables (`blocks`, `svg_blobs`, `icons`, `folders`, 6 sorted lookup tables)
//! - Block-deflated verbatim SVG payload

use std::cmp::Ordering;
use std::str;

const PACK_MAGIC: &[u8; 8] = b"NMDFIPK1";
const HEADER_SIZE: usize = 128;

const BLOCK_STRIDE: usize = 12;
const SVG_BLOB_STRIDE: usize = 16;
const ICON_STRIDE: usize = 4;
const FOLDER_STRIDE: usize = 4;
const LOOKUP_STRIDE: usize = 8;

static PACK_BYTES: &[u8] = include_bytes!("../data/vscode-icons.pack");

pub(crate) const PACK: Pack = Pack::parse(PACK_BYTES);

#[derive(Clone, Copy)]
pub(crate) struct BlockDesc {
    pub comp_offset: u32,
    pub comp_len: u32,
    pub raw_len: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct SvgBlob {
    pub name: &'static str,
    pub block_idx: u16,
    pub offset: u32,
    pub len: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct IconEntry {
    pub dark_svg: u16,
    pub light_svg: u16,
}

#[derive(Clone, Copy)]
pub(crate) struct FolderEntry {
    pub closed_icon: u16,
    pub opened_icon: u16,
}

#[derive(Clone, Copy)]
pub(crate) struct StrTable {
    entries: &'static [u8],
    count: usize,
}

impl StrTable {
    #[cfg(test)]
    pub(crate) fn len(self) -> usize {
        self.count
    }

    #[cfg(test)]
    pub(crate) fn entry(self, strings: &'static [u8], idx: usize) -> (&'static [u8], u16) {
        (self.entry_key_bytes(strings, idx), self.entry_value(idx))
    }

    pub(crate) fn lookup(self, strings: &'static [u8], key: &str) -> Option<u16> {
        if self.count == 0 {
            return None;
        }

        let target = key.as_bytes();
        let mut lo = 0usize;
        let mut hi = self.count;

        while lo < hi {
            let mid = lo + (hi - lo) / 2;

            match self.entry_key_bytes(strings, mid).cmp(target) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Some(self.entry_value(mid)),
            }
        }

        None
    }

    fn entry_key_bytes(self, strings: &'static [u8], idx: usize) -> &'static [u8] {
        let base = idx * LOOKUP_STRIDE;
        let off = read_u32(self.entries, base) as usize;
        let len = read_u16(self.entries, base + 4) as usize;
        strings.get(off..off.saturating_add(len)).unwrap_or(&[])
    }

    fn entry_value(self, idx: usize) -> u16 {
        read_u16(self.entries, idx * LOOKUP_STRIDE + 6)
    }
}

pub(crate) struct Pack {
    pub default_file_icon: u16,
    pub default_folder_closed_icon: u16,
    pub default_folder_opened_icon: u16,
    pub upstream_version: &'static str,
    pub upstream_commit: &'static str,
    pub strings: &'static [u8],
    blocks: &'static [u8],
    blocks_count: usize,
    svg_blobs: &'static [u8],
    svg_blobs_count: usize,
    icons: &'static [u8],
    icons_count: usize,
    folders: &'static [u8],
    folders_count: usize,
    pub exact_file_names: StrTable,
    pub file_names: StrTable,
    pub exact_file_exts: StrTable,
    pub file_exts: StrTable,
    pub exact_folder_names: StrTable,
    pub folder_names: StrTable,
    pub payload: &'static [u8],
}

impl Pack {
    const fn parse(bytes: &'static [u8]) -> Self {
        assert!(bytes.len() >= HEADER_SIZE, "vscode-icons.pack too short");

        let mut i = 0;

        while i < PACK_MAGIC.len() {
            assert!(bytes[i] == PACK_MAGIC[i], "invalid vscode-icons.pack magic");
            i += 1;
        }

        let default_file_icon = read_u16(bytes, 8);
        let default_folder_closed_icon = read_u16(bytes, 10);
        let default_folder_opened_icon = read_u16(bytes, 12);

        let strings = slice_bytes(
            bytes,
            read_u32(bytes, 16) as usize,
            read_u32(bytes, 20) as usize,
        );

        let upstream_version = slice_utf8(
            strings,
            read_u32(bytes, 24) as usize,
            read_u32(bytes, 28) as usize,
        );

        let upstream_commit = slice_utf8(
            strings,
            read_u32(bytes, 32) as usize,
            read_u32(bytes, 36) as usize,
        );

        let (blocks, blocks_count) = read_table_bytes(bytes, 40, BLOCK_STRIDE);
        let (svg_blobs, svg_blobs_count) = read_table_bytes(bytes, 48, SVG_BLOB_STRIDE);
        let (icons, icons_count) = read_table_bytes(bytes, 56, ICON_STRIDE);
        let (folders, folders_count) = read_table_bytes(bytes, 64, FOLDER_STRIDE);

        assert!(
            (default_file_icon as usize) < icons_count,
            "default file icon out of bounds"
        );
        assert!(
            (default_folder_closed_icon as usize) < icons_count,
            "default closed folder icon out of bounds"
        );
        assert!(
            (default_folder_opened_icon as usize) < icons_count,
            "default opened folder icon out of bounds"
        );

        let exact_file_names = read_str_table(bytes, 72);
        let file_names = read_str_table(bytes, 80);
        let exact_file_exts = read_str_table(bytes, 88);
        let file_exts = read_str_table(bytes, 96);
        let exact_folder_names = read_str_table(bytes, 104);
        let folder_names = read_str_table(bytes, 112);

        let payload = slice_bytes(
            bytes,
            read_u32(bytes, 120) as usize,
            read_u32(bytes, 124) as usize,
        );

        Self {
            default_file_icon,
            default_folder_closed_icon,
            default_folder_opened_icon,
            upstream_version,
            upstream_commit,
            strings,
            blocks,
            blocks_count,
            svg_blobs,
            svg_blobs_count,
            icons,
            icons_count,
            folders,
            folders_count,
            exact_file_names,
            file_names,
            exact_file_exts,
            file_exts,
            exact_folder_names,
            folder_names,
            payload,
        }
    }

    pub(crate) fn svg_count(&self) -> usize {
        self.svg_blobs_count
    }

    #[cfg(test)]
    pub(crate) fn icons_count(&self) -> usize {
        self.icons_count
    }

    #[cfg(test)]
    pub(crate) fn folders_count(&self) -> usize {
        self.folders_count
    }

    pub(crate) fn block(&self, idx: usize) -> Option<BlockDesc> {
        if idx >= self.blocks_count {
            return None;
        }

        let base = idx * BLOCK_STRIDE;

        Some(BlockDesc {
            comp_offset: read_u32(self.blocks, base),
            comp_len: read_u32(self.blocks, base + 4),
            raw_len: read_u32(self.blocks, base + 8),
        })
    }

    pub(crate) fn svg_blob(&self, idx: usize) -> Option<SvgBlob> {
        if idx >= self.svg_blobs_count {
            return None;
        }

        let base = idx * SVG_BLOB_STRIDE;
        let name_off = read_u32(self.svg_blobs, base) as usize;
        let name_len = read_u16(self.svg_blobs, base + 4) as usize;

        let name = self
            .strings
            .get(name_off..name_off.saturating_add(name_len))
            .and_then(|slice| str::from_utf8(slice).ok())
            .unwrap_or("default_file.svg");

        Some(SvgBlob {
            name,
            block_idx: read_u16(self.svg_blobs, base + 6),
            offset: read_u32(self.svg_blobs, base + 8),
            len: read_u32(self.svg_blobs, base + 12),
        })
    }

    pub(crate) fn icon(&self, idx: usize) -> Option<IconEntry> {
        if idx >= self.icons_count {
            return None;
        }

        let base = idx * ICON_STRIDE;
        Some(IconEntry {
            dark_svg: read_u16(self.icons, base),
            light_svg: read_u16(self.icons, base + 2),
        })
    }

    pub(crate) fn folder(&self, idx: usize) -> Option<FolderEntry> {
        if idx >= self.folders_count {
            return None;
        }

        let base = idx * FOLDER_STRIDE;
        Some(FolderEntry {
            closed_icon: read_u16(self.folders, base),
            opened_icon: read_u16(self.folders, base + 2),
        })
    }
}

const fn read_u16(data: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([data[off], data[off + 1]])
}

const fn read_u32(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

const fn slice_bytes(data: &'static [u8], offset: usize, len: usize) -> &'static [u8] {
    assert!(offset <= data.len(), "pack section offset out of bounds");
    let (_, tail) = data.split_at(offset);
    assert!(len <= tail.len(), "pack section length out of bounds");
    let (slice, _) = tail.split_at(len);
    slice
}

const fn slice_utf8(data: &'static [u8], offset: usize, len: usize) -> &'static str {
    let raw = slice_bytes(data, offset, len);

    match str::from_utf8(raw) {
        Ok(text) => text,
        Err(_) => panic!("pack header string is not valid UTF-8"),
    }
}

const fn read_table_bytes(
    bytes: &'static [u8],
    header_off: usize,
    stride: usize,
) -> (&'static [u8], usize) {
    let off = read_u32(bytes, header_off) as usize;
    let count = read_u32(bytes, header_off + 4) as usize;
    let Some(byte_len) = count.checked_mul(stride) else {
        panic!("pack table byte length overflow");
    };
    (slice_bytes(bytes, off, byte_len), count)
}

const fn read_str_table(bytes: &'static [u8], header_off: usize) -> StrTable {
    let (entries, count) = read_table_bytes(bytes, header_off, LOOKUP_STRIDE);
    StrTable { entries, count }
}
