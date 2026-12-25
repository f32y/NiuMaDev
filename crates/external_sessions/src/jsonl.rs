use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::Value;

/// Maximum bytes buffered for a single JSONL line (8 MiB covers inline images without unbounded RAM).
pub const MAX_JSONL_LINE_BYTES: usize = 8 * 1024 * 1024;

/// Files at or below this byte threshold get a single full-file prefiltered summary pass with exact
/// message counts; larger files use bounded head + tail scanning.
pub const FAST_FULL_SCAN_MAX_BYTES: u64 = 256 * 1024;

/// Maximum bytes scanned from the beginning of a large JSONL file while searching for summary fields.
pub const HEAD_SCAN_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Bytes inspected from the end of a large JSONL file to capture latest titles, model, and timestamps.
pub const TAIL_SCAN_BYTES: u64 = 128 * 1024;

/// File metadata snapshot used for cache validation and External Sync watermarks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileWatermark {
    pub mtime_ms: u64,
    pub size_bytes: u64,
}

/// Builds a `FileWatermark` from an already-fetched `fs::Metadata` (avoids redundant stat calls
/// when walking directories via `DirEntry::metadata`).
pub fn watermark_from_metadata(meta: &Metadata) -> Option<FileWatermark> {
    if !meta.is_file() {
        return None;
    }

    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_millis() as u64);

    Some(FileWatermark {
        mtime_ms,
        size_bytes: meta.len(),
    })
}

/// Reads modification timestamp (epoch ms) and byte length of `path`.
pub fn read_file_watermark(path: &Path) -> Option<FileWatermark> {
    let meta = fs::metadata(path).ok()?;
    watermark_from_metadata(&meta)
}

/// Parses a trimmed JSONL byte slice into a `serde_json::Value` with lossy UTF-8 fallback.
pub fn parse_jsonl_bytes(trimmed: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(trimmed).ok().or_else(|| {
        let lossy = String::from_utf8_lossy(trimmed);
        serde_json::from_str::<Value>(&lossy).ok()
    })
}

/// Fast byte-slice substring match used to prefilter raw JSONL lines before JSON parsing.
pub fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }

    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut i = 0;

    while i <= limit {
        let Some(rel) = haystack[i..=limit].iter().position(|&b| b == first) else {
            return false;
        };

        let pos = i + rel;

        if &haystack[pos..pos + needle.len()] == needle {
            return true;
        }

        i = pos + 1;
    }

    false
}

/// Streams raw trimmed JSONL lines from `path` with bounded per-line memory and optional total byte cap.
///
/// The callback receives `(trimmed_line_bytes, total_bytes_read_so_far)` and returns `false` to stop.
pub fn for_each_jsonl_line(
    path: &Path,
    max_bytes: Option<u64>,
    mut on_line: impl FnMut(&[u8], u64) -> bool,
) -> io::Result<()> {
    for_each_jsonl_line_inner(path, max_bytes, &mut on_line)
}

#[inline(never)]
fn for_each_jsonl_line_inner(
    path: &Path,
    max_bytes: Option<u64>,
    on_line: &mut dyn FnMut(&[u8], u64) -> bool,
) -> io::Result<()> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line_buf = Vec::with_capacity(4096);
    let mut total_read: u64 = 0;

    loop {
        if let Some(limit) = max_bytes
            && total_read >= limit
        {
            break;
        }

        line_buf.clear();
        let mut oversized = false;
        let mut line_bytes: u64 = 0;

        loop {
            let available = reader.fill_buf()?;

            if available.is_empty() {
                break;
            }

            if let Some(newline_pos) = available.iter().position(|&byte| byte == b'\n') {
                let chunk = &available[..newline_pos];

                if !oversized && line_buf.len() + chunk.len() <= MAX_JSONL_LINE_BYTES {
                    line_buf.extend_from_slice(chunk);
                } else {
                    oversized = true;
                }

                let consumed = newline_pos + 1;
                reader.consume(consumed);
                line_bytes += consumed as u64;

                break;
            }

            let len = available.len();

            if !oversized && line_buf.len() + len <= MAX_JSONL_LINE_BYTES {
                line_buf.extend_from_slice(available);
            } else {
                oversized = true;
            }

            reader.consume(len);
            line_bytes += len as u64;

            if let Some(limit) = max_bytes
                && total_read + line_bytes >= limit
                && oversized
            {
                break;
            }
        }

        total_read += line_bytes;

        if line_bytes == 0 {
            break;
        }
        if oversized {
            continue;
        }
        if line_buf.last() == Some(&b'\r') {
            line_buf.pop();
        }

        let trimmed = trim_ascii_whitespace(&line_buf);

        if trimmed.is_empty() {
            continue;
        }
        if !on_line(trimmed, total_read) {
            break;
        }
    }

    Ok(())
}

/// Reads the trailing `tail_bytes` of `path` and invokes `on_line` for each complete JSONL line found.
pub fn for_each_jsonl_tail_line(
    path: &Path,
    tail_bytes: u64,
    mut on_line: impl FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    for_each_jsonl_tail_line_inner(path, tail_bytes, &mut on_line)
}

#[inline(never)]
fn for_each_jsonl_tail_line_inner(
    path: &Path,
    tail_bytes: u64,
    on_line: &mut dyn FnMut(&[u8]) -> bool,
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();

    if len == 0 {
        return Ok(());
    }

    let start = len.saturating_sub(tail_bytes);
    let read_len = (len - start) as usize;
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(read_len);
    file.take(len - start).read_to_end(&mut buf)?;

    // When seeking into the middle of a file, drop the leading partial line up to the first newline.
    let slice = if start > 0 {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => return Ok(()),
        }
    } else {
        buf.as_slice()
    };

    for raw_line in slice.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let trimmed = trim_ascii_whitespace(line);

        if trimmed.is_empty() {
            continue;
        }
        if !on_line(trimmed) {
            break;
        }
    }

    Ok(())
}

/// Which pass of [`scan_jsonl_bounded`] is invoking the callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonlScanPass {
    Full,
    Head,
    Tail,
}

/// Flow-control signal returned by [`scan_jsonl_bounded`] callbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanControl {
    Continue,
    StopPass,
    Abort,
}

/// Runs a fast full scan for files at or below `FAST_FULL_SCAN_MAX_BYTES`, or a bounded
/// head + tail scan for larger files so external session discovery stays O(1) on huge logs.
pub fn scan_jsonl_bounded(
    path: &Path,
    size_bytes: u64,
    mut on_line: impl FnMut(&[u8], u64, JsonlScanPass) -> ScanControl,
) {
    if size_bytes <= FAST_FULL_SCAN_MAX_BYTES {
        let _ = for_each_jsonl_line(path, None, |line, bytes_read| {
            matches!(
                on_line(line, bytes_read, JsonlScanPass::Full),
                ScanControl::Continue
            )
        });

        return;
    }

    let mut aborted = false;

    let _ = for_each_jsonl_line(
        path,
        Some(HEAD_SCAN_MAX_BYTES),
        |line, bytes_read| match on_line(line, bytes_read, JsonlScanPass::Head) {
            ScanControl::Continue => true,
            ScanControl::StopPass => false,
            ScanControl::Abort => {
                aborted = true;
                false
            }
        },
    );

    if !aborted {
        let _ = for_each_jsonl_tail_line(path, TAIL_SCAN_BYTES, |line| {
            matches!(on_line(line, 0, JsonlScanPass::Tail), ScanControl::Continue)
        });
    }
}

/// Streams JSON objects line-by-line from `path` with bounded per-line memory.
///
/// Lines exceeding `MAX_JSONL_LINE_BYTES` are skipped cleanly without aborting the rest of the file.
/// Return `false` from `on_value` to stop scanning early.
pub fn for_each_jsonl_value(
    path: &Path,
    mut on_value: impl FnMut(Value) -> bool,
) -> io::Result<()> {
    for_each_jsonl_value_inner(path, &mut on_value)
}

#[inline(never)]
fn for_each_jsonl_value_inner(
    path: &Path,
    on_value: &mut dyn FnMut(Value) -> bool,
) -> io::Result<()> {
    for_each_jsonl_line_inner(path, None, &mut |trimmed, _| {
        if let Some(value) = parse_jsonl_bytes(trimmed) {
            on_value(value)
        } else {
            true
        }
    })
}

fn trim_ascii_whitespace(mut slice: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }

    while let Some((&last, rest)) = slice.split_last() {
        if last.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }

    slice
}
