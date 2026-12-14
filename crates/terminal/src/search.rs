use rustc_hash::{FxHashMap, FxHashSet};

use crate::blocks::BlockSnapshot;
use crate::frame::PublishedFrame;
use crate::ghostty::{BlockReader, CellWide, SnapshotRow};

/// Search behavior options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOptions {
    pub case_sensitive: bool,
}

/// Location of one search hit across either a frozen command block or the live screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchMatchLocation {
    FrozenBlock { block_id: u64, row: usize },
    LiveViewport { row: usize },
}

/// One highlighted search hit with half-open cell column bounds `[start_col, end_col)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub location: SearchMatchLocation,
    pub start_col: u16,
    pub end_col: u16,
}

struct CachedRowLine {
    text: String,
    byte_to_col: Vec<u16>,
}

/// Caches plain-text projections and per-block search hits of frozen blocks by
/// `(block_id, generation)` so live output frames only re-search the live viewport (30-60 rows)
/// instead of rescanning tens of thousands of immutable frozen rows on every frame.
#[derive(Default)]
pub struct SearchCache {
    block_rows: FxHashMap<(u64, u64), Vec<CachedRowLine>>,
    cached_query: String,
    cached_options: SearchOptions,
    block_matches: FxHashMap<(u64, u64), Vec<SearchMatch>>,
}

impl SearchCache {
    pub fn clear(&mut self) {
        self.block_rows.clear();
        self.block_matches.clear();
        self.cached_query.clear();
    }

    pub fn search(
        &mut self,
        query: &str,
        options: SearchOptions,
        blocks: &BlockSnapshot,
        reader: &BlockReader,
        live_frame: &PublishedFrame,
    ) -> Vec<SearchMatch> {
        if query.is_empty() {
            return Vec::new();
        }

        if self.cached_query != query || self.cached_options != options {
            self.cached_query.clear();
            self.cached_query.push_str(query);

            self.cached_options = options;

            self.block_matches.clear();
        }

        let needle = if options.case_sensitive {
            query.to_string()
        } else {
            query.to_lowercase()
        };

        let needle_chars: Vec<char> = if options.case_sensitive || needle.is_ascii() {
            Vec::new()
        } else {
            needle.chars().collect()
        };

        let mut live_keys = FxHashSet::default();
        let mut matches = Vec::new();
        let mut palette_opt = None;

        for entry in blocks.entries() {
            let key = (entry.handle.id(), entry.handle.generation());

            live_keys.insert(key);

            if let Some(cached_hits) = self.block_matches.get(&key) {
                matches.extend_from_slice(cached_hits);

                continue;
            }

            if !self.block_rows.contains_key(&key)
                && let Some(block_ref) = reader.acquire(entry.handle)
            {
                let palette = palette_opt.get_or_insert_with(|| reader.palette());
                let cols = block_ref.cols();

                let mut rows = Vec::with_capacity(entry.rows);

                for row_idx in 0..entry.rows {
                    if let Ok(Some(snapshot)) = block_ref.read_row(row_idx, palette) {
                        rows.push(project_row(&snapshot, cols));
                    } else {
                        rows.push(CachedRowLine {
                            text: String::new(),
                            byte_to_col: Vec::new(),
                        });
                    }
                }

                self.block_rows.insert(key, rows);
            }

            let mut block_hits = Vec::new();

            if let Some(rows) = self.block_rows.get(&key) {
                for (row_idx, cached) in rows.iter().enumerate() {
                    find_row_matches(
                        cached,
                        &needle,
                        &needle_chars,
                        options.case_sensitive,
                        SearchMatchLocation::FrozenBlock {
                            block_id: entry.handle.id(),
                            row: row_idx,
                        },
                        &mut block_hits,
                    );
                }
            }

            matches.extend_from_slice(&block_hits);
            self.block_matches.insert(key, block_hits);
        }

        // Prune stale entries for evicted or reflowed blocks.
        self.block_rows.retain(|key, _| live_keys.contains(key));
        self.block_matches.retain(|key, _| live_keys.contains(key));

        let sb = &live_frame.live_scrollback;
        let scrollback_rows = sb.total_scrollback_rows;

        for (offset, row) in sb.rows.iter().enumerate() {
            let projected = project_row(row, sb.cols.max(live_frame.cols));

            find_row_matches(
                &projected,
                &needle,
                &needle_chars,
                options.case_sensitive,
                SearchMatchLocation::LiveViewport {
                    row: sb.start_row + offset,
                },
                &mut matches,
            );
        }

        for (row_idx, row) in live_frame.rows_data.iter().enumerate() {
            let projected = project_row(row, live_frame.cols);

            find_row_matches(
                &projected,
                &needle,
                &needle_chars,
                options.case_sensitive,
                SearchMatchLocation::LiveViewport {
                    row: scrollback_rows + row_idx,
                },
                &mut matches,
            );
        }

        matches
    }
}

fn project_row(row: &SnapshotRow, cols: u16) -> CachedRowLine {
    let mut text = String::with_capacity(cols as usize);
    let mut byte_to_col = Vec::with_capacity(cols as usize);
    let mut cursor_col = 0u16;

    for cell in &row.cells {
        while cursor_col < cell.col {
            text.push(' ');
            byte_to_col.push(cursor_col);

            cursor_col += 1;
        }

        if matches!(cell.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
            cursor_col = cell.col.saturating_add(1);

            continue;
        }

        let cell_width = if cell.wide == CellWide::Wide { 2 } else { 1 };

        let piece = if cell.text.is_empty() {
            " "
        } else {
            cell.text.as_str()
        };

        for _ in piece.as_bytes() {
            byte_to_col.push(cell.col);
        }

        text.push_str(piece);

        cursor_col = cell.col.saturating_add(cell_width);
    }

    // Sentinel end column for converting match end byte offsets cleanly.
    byte_to_col.push(cursor_col);

    CachedRowLine { text, byte_to_col }
}

fn find_row_matches(
    line: &CachedRowLine,
    needle: &str,
    needle_chars: &[char],
    case_sensitive: bool,
    location: SearchMatchLocation,
    out: &mut Vec<SearchMatch>,
) {
    if line.text.is_empty() || needle.is_empty() {
        return;
    }

    if case_sensitive {
        for (byte_start, matched) in line.text.match_indices(needle) {
            let byte_end = byte_start + matched.len();
            let start_col = line.byte_to_col.get(byte_start).copied().unwrap_or(0);

            let end_col = line
                .byte_to_col
                .get(byte_end)
                .copied()
                .unwrap_or_else(|| start_col.saturating_add(1));

            out.push(SearchMatch {
                location,
                start_col,
                end_col: end_col.max(start_col.saturating_add(1)),
            });
        }

        return;
    }

    // Zero-allocation ASCII fast path for case-insensitive matching.
    if needle.is_ascii() && line.text.is_ascii() {
        let hay = line.text.as_bytes();
        let pat = needle.as_bytes();

        if hay.len() < pat.len() {
            return;
        }

        let mut idx = 0usize;

        while idx + pat.len() <= hay.len() {
            if hay[idx..idx + pat.len()].eq_ignore_ascii_case(pat) {
                let start_col = line.byte_to_col.get(idx).copied().unwrap_or(0);

                let end_col = line
                    .byte_to_col
                    .get(idx + pat.len())
                    .copied()
                    .unwrap_or_else(|| start_col.saturating_add(1));

                out.push(SearchMatch {
                    location,
                    start_col,
                    end_col: end_col.max(start_col.saturating_add(1)),
                });

                idx += pat.len();
            } else {
                idx += 1;
            }
        }

        return;
    }

    // Case-insensitive Unicode search maps char offsets back to byte indices in `line.text`
    // so Unicode case-folding length differences never panic on byte slicing.
    let owned_needle_chars;

    let needle_chars = if needle_chars.is_empty() {
        owned_needle_chars = needle.chars().collect::<Vec<_>>();

        owned_needle_chars.as_slice()
    } else {
        needle_chars
    };

    let mut lowered_chars = Vec::with_capacity(line.text.len());
    let mut lowered_to_orig_byte = Vec::with_capacity(line.text.len());

    for (orig_byte, ch) in line.text.char_indices() {
        for lower_ch in ch.to_lowercase() {
            lowered_chars.push(lower_ch);
            lowered_to_orig_byte.push(orig_byte);
        }
    }

    if lowered_chars.len() < needle_chars.len() {
        return;
    }

    let mut idx = 0usize;

    while idx + needle_chars.len() <= lowered_chars.len() {
        if lowered_chars[idx..idx + needle_chars.len()] == *needle_chars {
            let start_byte = lowered_to_orig_byte[idx];
            let end_idx = idx + needle_chars.len();

            let end_byte = lowered_to_orig_byte
                .get(end_idx)
                .copied()
                .unwrap_or(line.text.len());

            let start_col = line.byte_to_col.get(start_byte).copied().unwrap_or(0);

            let end_col = line
                .byte_to_col
                .get(end_byte)
                .copied()
                .unwrap_or_else(|| start_col.saturating_add(1));

            out.push(SearchMatch {
                location,
                start_col,
                end_col: end_col.max(start_col.saturating_add(1)),
            });

            idx += needle_chars.len();
        } else {
            idx += 1;
        }
    }
}
