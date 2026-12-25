//! Lazy pure-Rust syntax highlighting powered by `syntect` (`fancy-regex`) and `two-face`.
//!
//! Syntax packdump decompression happens lazily on a background thread on the first closed code
//! block or diff card so application startup pays zero syntax-loading overhead. Render passes use
//! strictly read-only cache peeks and never mutate LRU state or block the UI thread.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use gpui::{
    App, AppContext, EntityId, FontStyle, FontWeight, HighlightStyle, Hsla, Rgba, SharedString,
    Task, WeakEntity,
};
use nmd_ui::Theme;
use rustc_hash::{FxHashMap, FxHashSet};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle as SyntectFontStyle, Style as SyntectStyle};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use two_face::syntax;
use two_face::theme::{self, EmbeddedLazyThemeSet, EmbeddedThemeName};

use crate::cache_util::{ContentDigest, FNV_OFFSET_BASIS, fnv_mix};
use crate::diff_stats::{DiffLineType, DiffPreviewLine, FileDiffSummary};

pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;
pub const MAX_HIGHLIGHT_BLOCK_BYTES: usize = 128 * 1024;
pub const DIFF_HIGHLIGHT_CHUNK_LINES: usize = 128;
pub const MAX_HIGHLIGHT_CACHE_ENTRIES: usize = 200;
pub const MAX_HIGHLIGHT_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// A single highlighted byte span inside a code block or diff line.
pub type HighlightRun = (Range<usize>, HighlightStyle);

/// Highlighted token runs for a complete code block (byte ranges relative to the rendered string).
pub type HighlightedCode = Rc<[HighlightRun]>;

/// Highlighted token runs per line for an expanded diff card.
pub type HighlightedDiffLines = Rc<[Vec<HighlightRun>]>;

/// Diagnostic snapshot for the bounded syntax-highlight cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HighlightCacheStats {
    pub entries: usize,
    pub total_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HighlightCacheKey {
    ty: CacheType,
    sip_hash: u64,
    fnv_hash: u64,
    byte_len: usize,
    theme: EmbeddedThemeName,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CacheType {
    Code,
    Diff,
    DiffChunk,
}

#[derive(Clone)]
enum CachedHighlightValue {
    Code(HighlightedCode),
    Diff(HighlightedDiffLines),
}

enum ComputedHighlightValue {
    Code(Vec<HighlightRun>),
    Diff(Vec<Vec<HighlightRun>>),
}

impl From<ComputedHighlightValue> for CachedHighlightValue {
    fn from(value: ComputedHighlightValue) -> Self {
        match value {
            ComputedHighlightValue::Code(runs) => Self::Code(Rc::from(runs)),
            ComputedHighlightValue::Diff(lines) => Self::Diff(Rc::from(lines)),
        }
    }
}

impl CachedHighlightValue {
    fn estimated_bytes(&self) -> usize {
        match self {
            Self::Code(runs) => runs.len().saturating_mul(size_of::<HighlightRun>()) + 64,
            Self::Diff(lines) => {
                let inner_runs: usize = lines.iter().map(Vec::len).sum();
                lines.len().saturating_mul(size_of::<Vec<HighlightRun>>())
                    + inner_runs.saturating_mul(size_of::<HighlightRun>())
                    + 64
            }
        }
    }
}

/// Asynchronous highlight job collected during render and dispatched after view borrows drop.
#[derive(Clone)]
pub enum HighlightRequest {
    Code {
        key: HighlightCacheKey,
        language: SharedString,
        code: SharedString,
        theme: EmbeddedThemeName,
    },
    Diff {
        key: HighlightCacheKey,
        language: SharedString,
        lines: Arc<Vec<DiffPreviewLine>>,
        line_limit: usize,
        theme: EmbeddedThemeName,
    },
    DiffChunk {
        key: HighlightCacheKey,
        language: SharedString,
        lines: Arc<Vec<DiffPreviewLine>>,
        start_line: usize,
        end_line: usize,
        theme: EmbeddedThemeName,
    },
}

impl HighlightRequest {
    fn key(&self) -> HighlightCacheKey {
        match self {
            Self::Code { key, .. } | Self::Diff { key, .. } | Self::DiffChunk { key, .. } => *key,
        }
    }
}

struct HighlightEngine {
    syntax_set: SyntaxSet,
    theme_set: EmbeddedLazyThemeSet,
}

impl HighlightEngine {
    fn load() -> Self {
        Self {
            syntax_set: syntax::extra_newlines(),
            theme_set: theme::extra(),
        }
    }

    fn find_syntax(&self, raw_token: &str) -> Option<&SyntaxReference> {
        let normalized = normalize_language_token(raw_token)?;
        self.syntax_set
            .find_syntax_by_extension(normalized)
            .or_else(|| self.syntax_set.find_syntax_by_token(normalized))
    }

    fn highlight_code(
        &self,
        code: &str,
        language: &str,
        theme_name: EmbeddedThemeName,
    ) -> Vec<HighlightRun> {
        if code.is_empty() || code.len() > MAX_HIGHLIGHT_BLOCK_BYTES {
            return Vec::new();
        }
        let Some(syntax) = self.find_syntax(language) else {
            return Vec::new();
        };

        let theme = self.theme_set.get(theme_name);
        let mut highlighter = HighlightLines::new(syntax, theme);
        let mut runs = Vec::new();
        let mut line_offset = 0usize;

        for raw_line in code.split_inclusive('\n') {
            let line_len = raw_line.len();
            let trimmed_len = raw_line.trim_end_matches(['\r', '\n']).len();

            if line_len <= MAX_HIGHLIGHT_LINE_BYTES && trimmed_len > 0 {
                let mut line_buf = String::new();

                let input = if raw_line.ends_with('\n') {
                    raw_line
                } else {
                    line_buf.reserve(line_len + 1);
                    line_buf.push_str(raw_line);
                    line_buf.push('\n');
                    line_buf.as_str()
                };

                if let Ok(ranges) = highlighter.highlight_line(input, &self.syntax_set) {
                    let mut cursor = 0usize;

                    for (style, slice) in ranges {
                        let start = cursor.min(trimmed_len);
                        let end = (cursor + slice.len()).min(trimmed_len);
                        cursor = cursor.saturating_add(slice.len());

                        if start < end
                            && code.is_char_boundary(line_offset + start)
                            && code.is_char_boundary(line_offset + end)
                            && let Some(hl) = syntect_style_to_gpui(style)
                        {
                            runs.push(((line_offset + start)..(line_offset + end), hl));
                        }
                    }
                }
            }

            line_offset = line_offset.saturating_add(line_len);
        }

        runs
    }

    fn highlight_diff_slice(
        &self,
        slice: &[DiffPreviewLine],
        language: &str,
        theme_name: EmbeddedThemeName,
    ) -> Vec<Vec<HighlightRun>> {
        let count = slice.len();

        if count == 0 {
            return Vec::new();
        }

        let total_bytes: usize = slice.iter().map(|line| line.text.len()).sum();

        if total_bytes > MAX_HIGHLIGHT_BLOCK_BYTES {
            return vec![Vec::new(); count];
        }
        let Some(syntax) = self.find_syntax(language) else {
            return vec![Vec::new(); count];
        };

        let theme = self.theme_set.get(theme_name);
        let mut old_hl = HighlightLines::new(syntax, theme);
        let mut new_hl = HighlightLines::new(syntax, theme);
        let mut out = Vec::with_capacity(count);
        let mut scratch = String::new();

        for line in slice {
            match line.ty {
                DiffLineType::HunkSeparator { .. } => {
                    old_hl = HighlightLines::new(syntax, theme);
                    new_hl = HighlightLines::new(syntax, theme);
                    out.push(Vec::new());
                }
                DiffLineType::Context => {
                    let runs = highlight_single_diff_line(
                        &mut new_hl,
                        &self.syntax_set,
                        line.text.as_ref(),
                        &mut scratch,
                    );

                    // Advance old-side state alongside context lines without building discarded HighlightRuns.
                    advance_diff_line_state(
                        &mut old_hl,
                        &self.syntax_set,
                        line.text.as_ref(),
                        &mut scratch,
                    );

                    out.push(runs);
                }
                DiffLineType::Removed => {
                    out.push(highlight_single_diff_line(
                        &mut old_hl,
                        &self.syntax_set,
                        line.text.as_ref(),
                        &mut scratch,
                    ));
                }
                DiffLineType::Added => {
                    out.push(highlight_single_diff_line(
                        &mut new_hl,
                        &self.syntax_set,
                        line.text.as_ref(),
                        &mut scratch,
                    ));
                }
            }
        }

        out
    }
}

fn highlight_single_diff_line(
    highlighter: &mut HighlightLines<'_>,
    syntax_set: &SyntaxSet,
    text: &str,
    scratch: &mut String,
) -> Vec<HighlightRun> {
    if text.is_empty() || text.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return Vec::new();
    }

    scratch.clear();
    scratch.push_str(text);
    scratch.push('\n');

    let Ok(ranges) = highlighter.highlight_line(scratch.as_str(), syntax_set) else {
        return Vec::new();
    };

    let mut runs = Vec::new();
    let mut cursor = 0usize;
    let max_len = text.len();

    for (style, slice) in ranges {
        let start = cursor.min(max_len);
        let end = (cursor + slice.len()).min(max_len);
        cursor = cursor.saturating_add(slice.len());

        if start < end
            && text.is_char_boundary(start)
            && text.is_char_boundary(end)
            && let Some(hl) = syntect_style_to_gpui(style)
        {
            runs.push((start..end, hl));
        }
    }

    runs
}

fn advance_diff_line_state(
    highlighter: &mut HighlightLines<'_>,
    syntax_set: &SyntaxSet,
    text: &str,
    scratch: &mut String,
) {
    if text.is_empty() || text.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return;
    }

    scratch.clear();
    scratch.push_str(text);
    scratch.push('\n');
    let _ = highlighter.highlight_line(scratch.as_str(), syntax_set);
}

#[derive(Default)]
struct HighlightCache {
    map: FxHashMap<HighlightCacheKey, (CachedHighlightValue, usize)>,
    order: VecDeque<HighlightCacheKey>,
    total_bytes: usize,
    in_flight: FxHashSet<HighlightCacheKey>,
    generation: u64,
}

enum HighlightPeek {
    Hit(CachedHighlightValue),
    InFlight,
    Miss,
}

impl HighlightCache {
    /// Cache lookup safe to call during GPUI `render()`, promoting hot hits in the LRU queue.
    fn peek_status(&mut self, key: &HighlightCacheKey) -> HighlightPeek {
        if let Some((value, _)) = self.map.get(key) {
            let hit = value.clone();

            if self.order.back() != Some(key)
                && let Some(pos) = self.order.iter().position(|existing| existing == key)
            {
                self.order.remove(pos);
                self.order.push_back(*key);
            }

            HighlightPeek::Hit(hit)
        } else if self.in_flight.contains(key) {
            HighlightPeek::InFlight
        } else {
            HighlightPeek::Miss
        }
    }

    fn mark_in_flight(&mut self, key: HighlightCacheKey) -> bool {
        if self.map.contains_key(&key) {
            return false;
        }
        self.in_flight.insert(key)
    }

    fn insert(&mut self, key: HighlightCacheKey, value: CachedHighlightValue) {
        self.in_flight.remove(&key);
        let entry_bytes = value.estimated_bytes();

        if entry_bytes > MAX_HIGHLIGHT_CACHE_BYTES {
            return;
        }
        if let Some((_, prev_bytes)) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev_bytes);
            self.order.retain(|existing| existing != &key);
        }

        while self.map.len() >= MAX_HIGHLIGHT_CACHE_ENTRIES
            || self.total_bytes.saturating_add(entry_bytes) > MAX_HIGHLIGHT_CACHE_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some((_, freed)) = self.map.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(freed);
            }
        }

        self.map.insert(key, (value, entry_bytes));
        self.order.push_back(key);
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
    }

    fn insert_batch(
        &mut self,
        generation: u64,
        entries: Vec<(HighlightCacheKey, ComputedHighlightValue)>,
    ) {
        if self.generation != generation {
            return;
        }
        for (key, value) in entries {
            self.insert(key, value.into());
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.total_bytes = 0;
        self.in_flight.clear();
        self.generation = self.generation.wrapping_add(1);
    }
}

static HIGHLIGHT_ENGINE: OnceLock<HighlightEngine> = OnceLock::new();

thread_local! {
    static HIGHLIGHT_CACHE: RefCell<HighlightCache> = RefCell::new(HighlightCache::default());
}

struct HighlightInFlightBatchGuard {
    generation: u64,
    keys: Vec<HighlightCacheKey>,
    armed: bool,
}

impl HighlightInFlightBatchGuard {
    fn new(generation: u64, keys: Vec<HighlightCacheKey>) -> Self {
        Self {
            generation,
            keys,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for HighlightInFlightBatchGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        HIGHLIGHT_CACHE.with(|cache| {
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

/// Returns whether the background syntax packdump has been decompressed yet.
pub fn is_highlight_engine_loaded() -> bool {
    HIGHLIGHT_ENGINE.get().is_some()
}

/// Returns current bounded entry count, estimated byte usage, and engine load status.
pub fn highlight_cache_stats() -> HighlightCacheStats {
    HIGHLIGHT_CACHE.with(|cache| {
        let cache = cache.borrow();
        HighlightCacheStats {
            entries: cache.map.len(),
            total_bytes: cache.total_bytes,
        }
    })
}

/// Clears cached highlight runs (without unloading the process-wide syntax packdump).
pub fn clear_highlight_cache() {
    HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().clear());
}

/// Curated syntax highlight themes exposed in Settings -> Appearance (`id`, `label`).
pub const CURATED_CODE_THEMES: &[(&str, &str)] = &[
    ("github-light", "GitHub Light"),
    ("one-half-light", "One Half Light"),
    ("one-half-dark", "One Half Dark"),
    ("catppuccin-latte", "Catppuccin Latte"),
    ("catppuccin-frappe", "Catppuccin Frappe"),
    ("catppuccin-macchiato", "Catppuccin Macchiato"),
    ("catppuccin-mocha", "Catppuccin Mocha"),
    ("nord", "Nord"),
    ("dracula", "Dracula"),
    ("gruvbox-light", "Gruvbox Light"),
    ("gruvbox-dark", "Gruvbox Dark"),
    ("solarized-light", "Solarized Light"),
    ("solarized-dark", "Solarized Dark"),
    ("monokai", "Monokai"),
    ("zenburn", "Zenburn"),
];

fn parse_syntax_theme_override(raw: &str) -> Option<EmbeddedThemeName> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "github" | "github-light" | "github-light-default" => Some(EmbeddedThemeName::Github),
        "inspired-github" => Some(EmbeddedThemeName::InspiredGithub),
        "one-half-light" | "one-light" => Some(EmbeddedThemeName::OneHalfLight),
        "one-half-dark" | "one-dark-pro" | "github-dark" | "github-dark-default" => {
            Some(EmbeddedThemeName::OneHalfDark)
        }
        "catppuccin-latte" => Some(EmbeddedThemeName::CatppuccinLatte),
        "catppuccin-frappe" => Some(EmbeddedThemeName::CatppuccinFrappe),
        "catppuccin-macchiato" => Some(EmbeddedThemeName::CatppuccinMacchiato),
        "catppuccin-mocha" => Some(EmbeddedThemeName::CatppuccinMocha),
        "nord" => Some(EmbeddedThemeName::Nord),
        "dracula" => Some(EmbeddedThemeName::Dracula),
        "gruvbox-light" | "gruvbox-light-medium" => Some(EmbeddedThemeName::GruvboxLight),
        "gruvbox-dark" | "gruvbox-dark-medium" => Some(EmbeddedThemeName::GruvboxDark),
        "solarized-light" => Some(EmbeddedThemeName::SolarizedLight),
        "solarized-dark" => Some(EmbeddedThemeName::SolarizedDark),
        "monokai" | "monokai-extended" => Some(EmbeddedThemeName::MonokaiExtended),
        "zenburn" => Some(EmbeddedThemeName::Zenburn),
        _ => None,
    }
}

/// Maps the active NiuMaDev theme and appearance to an embedded `two-face` TextMate theme.
pub fn resolve_syntax_theme(theme: &Theme) -> EmbeddedThemeName {
    if let Some(override_name) = theme
        .code_theme
        .as_deref()
        .and_then(parse_syntax_theme_override)
    {
        return override_name;
    }

    match (theme.id.as_ref(), theme.is_dark()) {
        ("ocean", false) => EmbeddedThemeName::CatppuccinLatte,
        ("ocean", true) => EmbeddedThemeName::Nord,
        ("grove", false) => EmbeddedThemeName::GruvboxLight,
        ("grove", true) => EmbeddedThemeName::GruvboxDark,
        (_, false) => EmbeddedThemeName::Github,
        (_, true) => EmbeddedThemeName::OneHalfDark,
    }
}

/// Extracts a language hint token from a file path extension or special filename.
pub fn language_from_path(path: &str) -> Option<SharedString> {
    let p = Path::new(path);

    if let Some(ext) = p.extension().and_then(|s| s.to_str())
        && !ext.is_empty()
    {
        return Some(SharedString::from(ext.to_ascii_lowercase()));
    }

    let file_name = p.file_name().and_then(|s| s.to_str())?;

    match file_name.to_ascii_lowercase().as_str() {
        "dockerfile" => Some(SharedString::from("dockerfile")),
        "makefile" => Some(SharedString::from("makefile")),
        "cargo.lock" => Some(SharedString::from("toml")),
        _ => None,
    }
}

/// Outcome of a whole-diff highlight lookup used by `DiffBodyElement` to avoid running both
/// whole-diff and chunked highlighting in parallel on the same lines.
pub enum DiffHighlightLookup {
    Ready(HighlightedDiffLines),
    Pending,
    UseChunked,
}

/// Read-only cache lookup for a closed code block; populates `pending` on cache miss.
///
/// Unclosed streaming code blocks (`!is_closed`) and oversized blocks (`> 128 KiB`) always stay
/// plain text and never enqueue highlight work.
pub fn peek_or_queue_code_highlight(
    language: Option<&SharedString>,
    code: &SharedString,
    is_closed: bool,
    theme: &Theme,
    pending: &mut Vec<HighlightRequest>,
) -> Option<HighlightedCode> {
    peek_or_queue_code_highlight_with_digest(language, code, None, is_closed, theme, pending)
}

/// Cache lookup for a closed code block using an optional precomputed [`ContentDigest`] to avoid
/// re-hashing the full source bytes on every render frame.
pub(crate) fn peek_or_queue_code_highlight_with_digest(
    language: Option<&SharedString>,
    code: &SharedString,
    digest: Option<ContentDigest>,
    is_closed: bool,
    theme: &Theme,
    pending: &mut Vec<HighlightRequest>,
) -> Option<HighlightedCode> {
    if !is_closed || code.is_empty() || code.len() > MAX_HIGHLIGHT_BLOCK_BYTES {
        return None;
    }

    let lang = language?;
    normalize_language_token(lang.as_ref())?;
    let theme_name = resolve_syntax_theme(theme);
    let key = make_code_key_with_digest(lang.as_ref(), code.as_ref(), digest, theme_name);

    match HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().peek_status(&key)) {
        HighlightPeek::Hit(CachedHighlightValue::Code(runs)) => return Some(runs),
        HighlightPeek::Hit(_) | HighlightPeek::InFlight => return None,
        HighlightPeek::Miss => {}
    }

    if !pending.iter().any(|req| req.key() == key) {
        pending.push(HighlightRequest::Code {
            key,
            language: lang.clone(),
            code: code.clone(),
            theme: theme_name,
        });
    }

    None
}

/// Read-only cache lookup for an expanded diff card using its precomputed `content_hash`.
pub fn peek_or_queue_diff_highlight(
    file: &FileDiffSummary,
    line_limit: usize,
    theme: &Theme,
    pending: &mut Vec<HighlightRequest>,
) -> DiffHighlightLookup {
    let count = file.lines.len().min(line_limit);

    if count == 0 {
        return DiffHighlightLookup::Pending;
    }
    if count == file.lines.len() && file.total_text_bytes > MAX_HIGHLIGHT_BLOCK_BYTES {
        return DiffHighlightLookup::UseChunked;
    }
    let Some(lang) = language_from_path(file.path.as_ref()) else {
        return DiffHighlightLookup::Pending;
    };
    if normalize_language_token(lang.as_ref()).is_none() {
        return DiffHighlightLookup::Pending;
    }

    let theme_name = resolve_syntax_theme(theme);
    let key = make_diff_key(lang.as_ref(), file.content_hash, count, theme_name);

    match HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().peek_status(&key)) {
        HighlightPeek::Hit(CachedHighlightValue::Diff(highlighted)) => {
            return DiffHighlightLookup::Ready(highlighted);
        }
        HighlightPeek::Hit(_) | HighlightPeek::InFlight => return DiffHighlightLookup::Pending,
        HighlightPeek::Miss => {}
    }

    if file.total_text_bytes > MAX_HIGHLIGHT_BLOCK_BYTES {
        let visible_bytes: usize = file
            .lines
            .iter()
            .take(count)
            .map(|line| line.text.len())
            .sum();

        if visible_bytes > MAX_HIGHLIGHT_BLOCK_BYTES {
            return DiffHighlightLookup::UseChunked;
        }
    }

    if !pending.iter().any(|req| req.key() == key) {
        pending.push(HighlightRequest::Diff {
            key,
            language: lang,
            lines: Arc::clone(&file.lines),
            line_limit: count,
            theme: theme_name,
        });
    }

    DiffHighlightLookup::Pending
}

/// Read-only cache lookup for a bounded viewport chunk (`start_line..end_line`) of an oversized
/// diff card; appends a `DiffChunk` request on cache miss so large files stay highlighted on
/// visible lines without highlighting the entire file upfront.
pub fn peek_or_queue_diff_chunk_highlight(
    file: &FileDiffSummary,
    start_line: usize,
    end_line: usize,
    theme_name: EmbeddedThemeName,
    pending: &mut Vec<HighlightRequest>,
) -> Option<HighlightedDiffLines> {
    let start = start_line.min(file.lines.len());
    let end = end_line.min(file.lines.len());

    if start >= end {
        return None;
    }

    let lang = language_from_path(file.path.as_ref())?;
    normalize_language_token(lang.as_ref())?;
    let key = make_diff_chunk_key(lang.as_ref(), file.content_hash, start, end, theme_name);

    match HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().peek_status(&key)) {
        HighlightPeek::Hit(CachedHighlightValue::Diff(highlighted)) => return Some(highlighted),
        HighlightPeek::Hit(_) | HighlightPeek::InFlight => return None,
        HighlightPeek::Miss => {}
    }

    let chunk_bytes: usize = file.lines[start..end]
        .iter()
        .map(|line| line.text.len())
        .sum();

    if chunk_bytes > MAX_HIGHLIGHT_BLOCK_BYTES {
        return None;
    }

    if !pending.iter().any(|req| req.key() == key) {
        pending.push(HighlightRequest::DiffChunk {
            key,
            language: lang,
            lines: Arc::clone(&file.lines),
            start_line: start,
            end_line: end,
            theme: theme_name,
        });
    }

    None
}

/// Synchronously highlights a code block (loads the lazy engine if needed and stores into cache).
/// Intended for tests and foreground execution.
pub fn highlight_code_blocking(
    language: &str,
    code: &str,
    theme_name: EmbeddedThemeName,
) -> HighlightedCode {
    if code.is_empty() || code.len() > MAX_HIGHLIGHT_BLOCK_BYTES {
        return Rc::from([]);
    }

    let key = make_code_key_with_digest(language, code, None, theme_name);

    if let HighlightPeek::Hit(CachedHighlightValue::Code(runs)) =
        HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().peek_status(&key))
    {
        return runs;
    }

    let engine = HIGHLIGHT_ENGINE.get_or_init(HighlightEngine::load);
    let runs: HighlightedCode = Rc::from(engine.highlight_code(code, language, theme_name));

    HIGHLIGHT_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(key, CachedHighlightValue::Code(Rc::clone(&runs)));
    });

    runs
}

/// Dispatches deduplicated background highlight jobs and notifies `target` once results complete.
pub fn dispatch_highlight_requests<V: 'static>(
    requests: Vec<HighlightRequest>,
    target: WeakEntity<V>,
    cx: &mut App,
) {
    let Some((generation, mut guard, bg_task)) = spawn_highlight_batch(requests, cx) else {
        return;
    };

    cx.spawn(async move |cx| {
        let finished = bg_task.await;
        HIGHLIGHT_CACHE.with(|cache| {
            cache.borrow_mut().insert_batch(generation, finished);
        });
        guard.disarm();
        let _ = target.update(cx, |_view, cx| {
            cx.notify();
        });
    })
    .detach();
}

/// Dispatches deduplicated background highlight jobs and notifies only `view_id` once
/// the batch finishes, avoiding full-window `window.refresh()` invalidation of sibling `PaneSlot`s.
pub fn dispatch_highlight_requests_for_view(
    requests: Vec<HighlightRequest>,
    view_id: EntityId,
    cx: &mut App,
) {
    let Some((generation, mut guard, bg_task)) = spawn_highlight_batch(requests, cx) else {
        return;
    };

    cx.spawn(async move |cx| {
        let finished = bg_task.await;
        HIGHLIGHT_CACHE.with(|cache| {
            cache.borrow_mut().insert_batch(generation, finished);
        });
        guard.disarm();
        cx.update(|cx| {
            cx.notify(view_id);
        });
    })
    .detach();
}

type HighlightBatchTask = Task<Vec<(HighlightCacheKey, ComputedHighlightValue)>>;

type SpawnedHighlightBatch = (u64, HighlightInFlightBatchGuard, HighlightBatchTask);

fn spawn_highlight_batch(
    requests: Vec<HighlightRequest>,
    cx: &App,
) -> Option<SpawnedHighlightBatch> {
    if requests.is_empty() {
        return None;
    }

    let (generation, queued, queued_keys) = HIGHLIGHT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let generation = cache.generation;
        let mut queued = Vec::new();
        let mut keys = Vec::new();

        for req in requests {
            let key = req.key();
            if cache.mark_in_flight(key) {
                keys.push(key);
                queued.push(req);
            }
        }

        (generation, queued, keys)
    });

    if queued.is_empty() {
        return None;
    }

    let guard = HighlightInFlightBatchGuard::new(generation, queued_keys);

    let bg_task = cx.background_spawn(async move {
        let engine = HIGHLIGHT_ENGINE.get_or_init(HighlightEngine::load);
        let mut finished = Vec::with_capacity(queued.len());

        for req in queued {
            match req {
                HighlightRequest::Code {
                    key,
                    language,
                    code,
                    theme,
                } => {
                    let runs = engine.highlight_code(code.as_ref(), language.as_ref(), theme);
                    finished.push((key, ComputedHighlightValue::Code(runs)));
                }
                HighlightRequest::Diff {
                    key,
                    language,
                    lines,
                    line_limit,
                    theme,
                } => {
                    let count = lines.len().min(line_limit);
                    let highlighted =
                        engine.highlight_diff_slice(&lines[..count], language.as_ref(), theme);
                    finished.push((key, ComputedHighlightValue::Diff(highlighted)));
                }
                HighlightRequest::DiffChunk {
                    key,
                    language,
                    lines,
                    start_line,
                    end_line,
                    theme,
                } => {
                    let start = start_line.min(lines.len());
                    let end = end_line.min(lines.len());
                    let highlighted =
                        engine.highlight_diff_slice(&lines[start..end], language.as_ref(), theme);
                    finished.push((key, ComputedHighlightValue::Diff(highlighted)));
                }
            }
        }

        finished
    });

    Some((generation, guard, bg_task))
}

fn make_code_key_with_digest(
    language: &str,
    code: &str,
    digest: Option<ContentDigest>,
    theme: EmbeddedThemeName,
) -> HighlightCacheKey {
    let norm = normalize_language_token(language).unwrap_or(language);
    let digest = digest.unwrap_or_else(|| ContentDigest::of_str(code));
    let mut sip = DefaultHasher::new();
    CacheType::Code.hash(&mut sip);
    norm.hash(&mut sip);
    digest.sip_hash.hash(&mut sip);
    theme.hash(&mut sip);
    let mut fnv = FNV_OFFSET_BASIS;
    fnv_mix(&mut fnv, norm.as_bytes());
    fnv_mix(&mut fnv, &[0xff]);
    fnv_mix(&mut fnv, &digest.fnv_hash.to_le_bytes());

    HighlightCacheKey {
        ty: CacheType::Code,
        sip_hash: sip.finish(),
        fnv_hash: fnv,
        byte_len: code.len(),
        theme,
    }
}

fn make_diff_key(
    language: &str,
    content_hash: u64,
    count: usize,
    theme: EmbeddedThemeName,
) -> HighlightCacheKey {
    let norm = normalize_language_token(language).unwrap_or(language);
    let mut sip = DefaultHasher::new();
    CacheType::Diff.hash(&mut sip);
    norm.hash(&mut sip);
    content_hash.hash(&mut sip);
    count.hash(&mut sip);
    theme.hash(&mut sip);

    HighlightCacheKey {
        ty: CacheType::Diff,
        sip_hash: sip.finish(),
        fnv_hash: content_hash,
        byte_len: count,
        theme,
    }
}

fn make_diff_chunk_key(
    language: &str,
    content_hash: u64,
    start_line: usize,
    end_line: usize,
    theme: EmbeddedThemeName,
) -> HighlightCacheKey {
    let norm = normalize_language_token(language).unwrap_or(language);
    let mut sip = DefaultHasher::new();
    CacheType::DiffChunk.hash(&mut sip);
    norm.hash(&mut sip);
    content_hash.hash(&mut sip);
    start_line.hash(&mut sip);
    end_line.hash(&mut sip);
    theme.hash(&mut sip);

    HighlightCacheKey {
        ty: CacheType::DiffChunk,
        sip_hash: sip.finish(),
        fnv_hash: content_hash ^ ((start_line as u64).rotate_left(17)),
        byte_len: end_line.saturating_sub(start_line),
        theme,
    }
}

fn normalize_language_token(raw: &str) -> Option<&str> {
    let trimmed = raw.trim().trim_start_matches('.');

    if trimmed.is_empty() {
        return None;
    }

    let token = match trimmed {
        "rust" | "Rust" | "RUST" | "rs" => "rs",
        "typescript" | "TypeScript" | "ts" => "ts",
        "tsx" | "TSX" => "tsx",
        "javascript" | "JavaScript" | "js" | "mjs" | "cjs" => "js",
        "jsx" | "JSX" => "jsx",
        "python" | "Python" | "py" | "py3" => "py",
        "shell" | "bash" | "zsh" | "sh" => "sh",
        "yaml" | "yml" => "yaml",
        "markdown" | "md" => "md",
        "json" | "jsonc" | "jsonl" => "json",
        "toml" => "toml",
        "golang" | "go" => "go",
        "cpp" | "c++" | "cxx" | "cc" | "hpp" => "cpp",
        "c" | "h" => "c",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "sql" => "sql",
        "swift" => "swift",
        "kotlin" | "kt" => "kt",
        "java" => "java",
        "ruby" | "rb" => "rb",
        "diff" | "patch" => "diff",
        "xml" | "svg" => "xml",
        "dockerfile" | "Dockerfile" => "Dockerfile",
        "makefile" | "Makefile" => "Makefile",
        "text" | "plain" | "plaintext" | "txt" => return None,
        other => other,
    };

    Some(token)
}

fn syntect_style_to_gpui(style: SyntectStyle) -> Option<HighlightStyle> {
    let fg = style.foreground;

    let color: Hsla = Rgba {
        r: f32::from(fg.r) / 255.0,
        g: f32::from(fg.g) / 255.0,
        b: f32::from(fg.b) / 255.0,
        a: f32::from(fg.a) / 255.0,
    }
    .into();

    let font_weight = style
        .font_style
        .contains(SyntectFontStyle::BOLD)
        .then_some(FontWeight::SEMIBOLD);
    let font_style = style
        .font_style
        .contains(SyntectFontStyle::ITALIC)
        .then_some(FontStyle::Italic);

    Some(HighlightStyle {
        color: Some(color),
        font_weight,
        font_style,
        ..HighlightStyle::default()
    })
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::{ToolDiff, ToolDiffChangeType};
    use nmd_ui::Theme;
    use two_face::theme::EmbeddedThemeName;

    use super::{
        DIFF_HIGHLIGHT_CHUNK_LINES, DiffHighlightLookup, MAX_HIGHLIGHT_BLOCK_BYTES,
        make_diff_chunk_key, make_diff_key, peek_or_queue_diff_chunk_highlight,
        peek_or_queue_diff_highlight, resolve_syntax_theme,
    };
    use crate::diff_stats::compute_tool_diff_summary;

    #[test]
    fn resolve_syntax_theme_honors_code_theme_override() {
        let light_default = Theme::default_light();
        assert_eq!(
            resolve_syntax_theme(&light_default),
            EmbeddedThemeName::Github
        );
        let dark_default = Theme::default_dark();
        assert_eq!(
            resolve_syntax_theme(&dark_default),
            EmbeddedThemeName::OneHalfDark
        );

        let dracula = Theme::default_light().with_code_theme(Some("dracula"));
        assert_eq!(resolve_syntax_theme(&dracula), EmbeddedThemeName::Dracula);
        let mocha = Theme::default_dark().with_code_theme(Some("catppuccin-mocha"));
        assert_eq!(
            resolve_syntax_theme(&mocha),
            EmbeddedThemeName::CatppuccinMocha
        );
        let follow = Theme::default_light().with_code_theme(Some("follow-theme"));
        assert_eq!(resolve_syntax_theme(&follow), EmbeddedThemeName::Github);
    }

    #[test]
    fn diff_highlight_key_uses_content_hash_and_skips_oversized_expanded_diffs() {
        let k1 = make_diff_key("rs", 100, 10, EmbeddedThemeName::Github);
        let k2 = make_diff_key("rs", 200, 10, EmbeddedThemeName::Github);
        let k3 = make_diff_key("rs", 100, 20, EmbeddedThemeName::Github);
        let k4 = make_diff_key("ts", 100, 10, EmbeddedThemeName::Github);
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k1, k4);
        let huge_lines: Vec<String> = (0..1_500)
            .map(|idx| format!("let line_{idx:04} = \"{}\";", "x".repeat(120)))
            .collect();

        let huge_diff = ToolDiff {
            path: "src/huge_hl.rs".to_string(),
            old_text: None,
            new_text: huge_lines.join("\n"),
            change_type: Some(ToolDiffChangeType::Added),
            truncated: None,
            precomputed: None,
        };
        let summary = compute_tool_diff_summary(&huge_diff);
        assert!(summary.total_text_bytes > MAX_HIGHLIGHT_BLOCK_BYTES);
        let theme = Theme::default_dark();
        let mut pending = Vec::new();

        // Full expanded view exceeds the highlight byte cap and delegates to chunked highlighting.
        assert!(matches!(
            peek_or_queue_diff_highlight(&summary, summary.lines.len(), &theme, &mut pending),
            DiffHighlightLookup::UseChunked
        ));
        assert!(pending.is_empty());

        // Bounded initial preview fits under the byte cap and queues background highlight work
        // without also triggering chunked highlighting.
        assert!(matches!(
            peek_or_queue_diff_highlight(&summary, 160, &theme, &mut pending),
            DiffHighlightLookup::Pending
        ));
        assert_eq!(pending.len(), 1);

        // Viewport chunk lookup queues only the requested 128-line slice of an oversized diff.
        let mut chunk_pending = Vec::new();

        let c1 = make_diff_chunk_key(
            "rs",
            summary.content_hash,
            0,
            128,
            EmbeddedThemeName::Github,
        );

        let c2 = make_diff_chunk_key(
            "rs",
            summary.content_hash,
            128,
            256,
            EmbeddedThemeName::Github,
        );

        assert_ne!(c1, c2);
        assert!(
            peek_or_queue_diff_chunk_highlight(
                &summary,
                0,
                DIFF_HIGHLIGHT_CHUNK_LINES,
                resolve_syntax_theme(&theme),
                &mut chunk_pending,
            )
            .is_none()
        );
        assert_eq!(chunk_pending.len(), 1);
    }

    #[test]
    fn clear_invalidates_in_flight_highlight_batch_generation() {
        use super::{
            ComputedHighlightValue, HighlightCache, HighlightPeek, make_code_key_with_digest,
        };

        let mut cache = HighlightCache::default();
        let key = make_code_key_with_digest("rs", "fn main() {}", None, EmbeddedThemeName::Github);
        assert!(cache.mark_in_flight(key));
        let stale_gen = cache.generation;
        cache.clear();
        assert_ne!(cache.generation, stale_gen);
        cache.insert_batch(
            stale_gen,
            vec![(key, ComputedHighlightValue::Code(Vec::new()))],
        );

        assert!(matches!(cache.peek_status(&key), HighlightPeek::Miss));
        let fresh_gen = cache.generation;
        cache.insert_batch(
            fresh_gen,
            vec![(key, ComputedHighlightValue::Code(Vec::new()))],
        );
        assert!(matches!(cache.peek_status(&key), HighlightPeek::Hit(_)));
    }

    #[test]
    fn syntax_highlight_enforces_streaming_size_bounds_theme_mapping_and_lru_caps() {
        use gpui::SharedString;
        use nmd_ui::Theme;

        use super::{
            MAX_HIGHLIGHT_BLOCK_BYTES, MAX_HIGHLIGHT_CACHE_BYTES, MAX_HIGHLIGHT_CACHE_ENTRIES,
            MAX_HIGHLIGHT_LINE_BYTES, clear_highlight_cache, highlight_cache_stats,
            highlight_code_blocking, peek_or_queue_code_highlight, resolve_syntax_theme,
        };

        clear_highlight_cache();
        let light_theme = Theme::default_light();
        let dark_theme = Theme::default_dark();
        assert_ne!(
            resolve_syntax_theme(&light_theme),
            resolve_syntax_theme(&dark_theme)
        );

        let lang = SharedString::from("rust");
        let sample = SharedString::from("pub fn greet(name: &str) -> usize {\n    name.len()\n}");
        let mut pending = Vec::new();
        assert!(
            peek_or_queue_code_highlight(Some(&lang), &sample, false, &light_theme, &mut pending)
                .is_none()
        );
        assert!(
            pending.is_empty(),
            "unclosed streaming code block must never schedule syntax highlighting"
        );

        let huge_code =
            SharedString::from("let x = 1;\n".repeat((MAX_HIGHLIGHT_BLOCK_BYTES / 10) + 64));

        assert!(huge_code.len() > MAX_HIGHLIGHT_BLOCK_BYTES);
        assert!(
            peek_or_queue_code_highlight(Some(&lang), &huge_code, true, &light_theme, &mut pending)
                .is_none()
        );
        assert!(
            pending.is_empty(),
            "code block above 128 KiB must fall back to plain text"
        );

        let theme_name = resolve_syntax_theme(&dark_theme);
        let runs = highlight_code_blocking("rust", sample.as_ref(), theme_name);
        assert!(
            !runs.is_empty(),
            "Rust snippet must produce colored highlight spans"
        );

        for (range, _) in runs.iter() {
            assert!(range.start < range.end);
            assert!(range.end <= sample.len());
            assert!(sample.is_char_boundary(range.start));
            assert!(sample.is_char_boundary(range.end));
        }

        let long_line = format!(
            "let s = \"{}\";\n",
            "a".repeat(MAX_HIGHLIGHT_LINE_BYTES + 64)
        );
        let mixed = format!("fn before() {{}}\n{long_line}fn after() {{}}");
        let mixed_runs = highlight_code_blocking("rust", &mixed, theme_name);

        let long_start = "fn before() {}\n".len();
        let long_end = long_start + long_line.len();
        assert!(!mixed_runs.is_empty());
        assert!(
            mixed_runs
                .iter()
                .all(|(range, _)| range.end <= long_start || range.start >= long_end),
            "single line exceeding 4 KiB must stay plain text"
        );

        clear_highlight_cache();

        for idx in 0..(MAX_HIGHLIGHT_CACHE_ENTRIES + 30) {
            let code = format!("pub const VALUE_{idx}: usize = {idx};");
            let _ = highlight_code_blocking("rust", &code, theme_name);
        }

        let stats = highlight_cache_stats();
        assert_eq!(stats.entries, MAX_HIGHLIGHT_CACHE_ENTRIES);
        assert!(stats.total_bytes <= MAX_HIGHLIGHT_CACHE_BYTES);
    }
}
