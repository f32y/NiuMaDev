//! Lazy pure-Rust syntax highlighting powered by `syntect` (`fancy-regex`) and `two-face`.
//!
//! Syntax packdump decompression happens lazily on the GPUI background thread pool on the first
//! closed code block or diff card so application startup pays zero syntax-loading overhead. After
//! an idle period with no new highlight work, a background timer drops the syntax engine off the
//! UI thread so the operating system can reclaim the compiled regex memory while cached results
//! stay live. Render passes use read-only cache peeks and never mutate LRU state or block the UI
//! thread.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, AppContext, AsyncApp, EntityId, FontStyle, FontWeight, HighlightStyle, Hsla, Rgba,
    SharedString, Task, WeakEntity,
};
use nmd_ui::Theme;
use parking_lot::Mutex;
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle as SyntectFontStyle, Style as SyntectStyle};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use two_face::syntax;
use two_face::theme::{self, EmbeddedLazyThemeSet, EmbeddedThemeName};

use crate::cache_util::{
    AssetPeek, ContentDigest, FNV_OFFSET_BASIS, InFlightBatchGuard, LruAssetCacheState, fnv_mix,
    push_unique_pending,
};
use crate::diff_stats::{DiffLineType, DiffPreviewLine, FileDiffSummary};

pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 4 * 1024;
pub const MAX_HIGHLIGHT_BLOCK_BYTES: usize = 128 * 1024;
pub const DIFF_HIGHLIGHT_CHUNK_LINES: usize = 128;
pub const MAX_HIGHLIGHT_CACHE_ENTRIES: usize = 200;
pub const MAX_HIGHLIGHT_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub const HIGHLIGHT_ENGINE_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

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

        let mut highlighter = HighlightLines::new(syntax, self.theme_set.get(theme_name));
        let mut runs = Vec::new();
        let mut line_offset = 0usize;
        let mut scratch = String::new();

        for raw_line in code.split_inclusive('\n') {
            let line_len = raw_line.len();
            let trimmed_len = raw_line.trim_end_matches(['\r', '\n']).len();

            if line_len <= MAX_HIGHLIGHT_LINE_BYTES && trimmed_len > 0 {
                let input = if raw_line.ends_with('\n') {
                    raw_line
                } else {
                    scratch.clear();
                    scratch.push_str(raw_line);
                    scratch.push('\n');
                    scratch.as_str()
                };

                append_highlighted_line_runs(
                    &mut highlighter,
                    &self.syntax_set,
                    input,
                    &raw_line[..trimmed_len],
                    line_offset,
                    &mut runs,
                );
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

                    if !line.text.is_empty() && line.text.len() <= MAX_HIGHLIGHT_LINE_BYTES {
                        let _ = old_hl.highlight_line(scratch.as_str(), &self.syntax_set);
                    }

                    out.push(runs);
                }
                DiffLineType::Removed => out.push(highlight_single_diff_line(
                    &mut old_hl,
                    &self.syntax_set,
                    line.text.as_ref(),
                    &mut scratch,
                )),
                DiffLineType::Added => out.push(highlight_single_diff_line(
                    &mut new_hl,
                    &self.syntax_set,
                    line.text.as_ref(),
                    &mut scratch,
                )),
            }
        }

        out
    }

    fn execute_request(
        &self,
        req: HighlightRequest,
    ) -> (HighlightCacheKey, ComputedHighlightValue) {
        match req {
            HighlightRequest::Code {
                key,
                language,
                code,
                theme,
            } => (
                key,
                ComputedHighlightValue::Code(self.highlight_code(&code, &language, theme)),
            ),
            HighlightRequest::Diff {
                key,
                language,
                lines,
                line_limit,
                theme,
            } => (
                key,
                ComputedHighlightValue::Diff(self.highlight_diff_slice(
                    &lines[..lines.len().min(line_limit)],
                    &language,
                    theme,
                )),
            ),
            HighlightRequest::DiffChunk {
                key,
                language,
                lines,
                start_line,
                end_line,
                theme,
            } => (
                key,
                ComputedHighlightValue::Diff(self.highlight_diff_slice(
                    &lines[start_line.min(lines.len())..end_line.min(lines.len())],
                    &language,
                    theme,
                )),
            ),
        }
    }
}

fn append_highlighted_line_runs(
    highlighter: &mut HighlightLines<'_>,
    syntax_set: &SyntaxSet,
    input_with_newline: &str,
    target: &str,
    base_offset: usize,
    out: &mut Vec<HighlightRun>,
) {
    let Ok(ranges) = highlighter.highlight_line(input_with_newline, syntax_set) else {
        return;
    };

    let mut cursor = 0usize;
    let max_len = target.len();

    for (style, slice) in ranges {
        let start = cursor.min(max_len);
        let end = (cursor + slice.len()).min(max_len);
        cursor = cursor.saturating_add(slice.len());

        if start < end && target.is_char_boundary(start) && target.is_char_boundary(end) {
            out.push((
                (base_offset + start)..(base_offset + end),
                syntect_style_to_gpui(style),
            ));
        }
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

    let mut runs = Vec::new();

    append_highlighted_line_runs(
        highlighter,
        syntax_set,
        scratch.as_str(),
        text,
        0,
        &mut runs,
    );

    runs
}

type HighlightCache = LruAssetCacheState<HighlightCacheKey, CachedHighlightValue>;

struct HighlightEngineSlot {
    engine: Option<Arc<HighlightEngine>>,
    active_jobs: usize,
    idle_gen: u64,
}

struct HighlightEngineStore {
    slot: Mutex<HighlightEngineSlot>,
}

struct HighlightEngineLease<'a> {
    store: &'a HighlightEngineStore,
    engine: Option<Arc<HighlightEngine>>,
    released: bool,
}

impl HighlightEngineLease<'_> {
    fn engine(&self) -> &HighlightEngine {
        self.engine
            .as_deref()
            .expect("highlight engine lease remains active until released")
    }

    fn release(mut self) -> u64 {
        // Drop the local Arc clone before updating active_jobs so the slot holds the sole
        // strong reference once this lease finishes.
        let _ = self.engine.take();
        self.finish()
    }

    fn finish(&mut self) -> u64 {
        if self.released {
            return 0;
        }

        self.released = true;
        let mut slot = self.store.slot.lock();
        slot.active_jobs = slot.active_jobs.saturating_sub(1);
        slot.idle_gen = slot.idle_gen.wrapping_add(1);

        slot.idle_gen
    }
}

impl Drop for HighlightEngineLease<'_> {
    fn drop(&mut self) {
        let _ = self.engine.take();
        let _ = self.finish();
    }
}

impl HighlightEngineStore {
    const fn new() -> Self {
        Self {
            slot: Mutex::new(HighlightEngineSlot {
                engine: None,
                active_jobs: 0,
                idle_gen: 0,
            }),
        }
    }

    fn is_loaded(&self) -> bool {
        self.slot.lock().engine.is_some()
    }

    fn acquire(&self) -> HighlightEngineLease<'_> {
        {
            let mut slot = self.slot.lock();

            if let Some(engine) = slot.engine.as_ref().map(Arc::clone) {
                slot.active_jobs += 1;
                slot.idle_gen = slot.idle_gen.wrapping_add(1);

                return HighlightEngineLease {
                    store: self,
                    engine: Some(engine),
                    released: false,
                };
            }
        }

        // Load outside the lock so concurrent callers do not block on packdump deserialization.
        let loaded = Arc::new(HighlightEngine::load());
        let mut slot = self.slot.lock();
        let engine = Arc::clone(slot.engine.get_or_insert(loaded));
        slot.active_jobs += 1;
        slot.idle_gen = slot.idle_gen.wrapping_add(1);

        HighlightEngineLease {
            store: self,
            engine: Some(engine),
            released: false,
        }
    }

    /// Evicts the cached engine when no jobs are active and no newer work ran since `expected_gen`.
    /// Returns the `Arc` so the caller drops it outside the lock on a background pool thread.
    fn unload_if_idle(&self, expected_gen: u64) -> Option<Arc<HighlightEngine>> {
        let mut slot = self.slot.lock();

        if slot.active_jobs == 0 && slot.idle_gen == expected_gen {
            slot.engine.take()
        } else {
            None
        }
    }
}

static HIGHLIGHT_ENGINE_STORE: HighlightEngineStore = HighlightEngineStore::new();

thread_local! {
    static HIGHLIGHT_CACHE: RefCell<HighlightCache> = RefCell::new(
        LruAssetCacheState::new(MAX_HIGHLIGHT_CACHE_ENTRIES, MAX_HIGHLIGHT_CACHE_BYTES)
    );
    static HIGHLIGHT_IDLE_UNLOAD_TASK: RefCell<Option<Task<()>>> = const { RefCell::new(None) };
}

fn cancel_idle_engine_unload() {
    HIGHLIGHT_IDLE_UNLOAD_TASK.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

fn schedule_idle_engine_unload(expected_gen: u64, cx: &mut AsyncApp) {
    let bg = cx.background_executor().clone();
    let timer_bg = bg.clone();

    let task = bg.spawn(async move {
        timer_bg.timer(HIGHLIGHT_ENGINE_IDLE_TIMEOUT).await;

        if let Some(evicted) = HIGHLIGHT_ENGINE_STORE.unload_if_idle(expected_gen) {
            drop(evicted);
        }
    });

    HIGHLIGHT_IDLE_UNLOAD_TASK.with(|slot| {
        *slot.borrow_mut() = Some(task);
    });
}

/// Returns whether the background syntax engine is currently loaded.
pub fn is_highlight_engine_loaded() -> bool {
    HIGHLIGHT_ENGINE_STORE.is_loaded()
}

/// Returns current bounded entry count and estimated byte usage of the highlight result cache.
pub fn highlight_cache_stats() -> HighlightCacheStats {
    HIGHLIGHT_CACHE.with(|cache| {
        let cache = cache.borrow();
        HighlightCacheStats {
            entries: cache.lru.len(),
            total_bytes: cache.lru.total_bytes(),
        }
    })
}

/// Clears cached highlight runs (without forcing an immediate unload of the syntax engine).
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

    match p.file_name()?.to_str()?.to_ascii_lowercase().as_str() {
        "dockerfile" => Some(SharedString::new_static("dockerfile")),
        "makefile" => Some(SharedString::new_static("makefile")),
        "cargo.lock" => Some(SharedString::new_static("toml")),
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
        AssetPeek::Hit(CachedHighlightValue::Code(runs)) => return Some(runs),
        AssetPeek::Hit(_) | AssetPeek::InFlight => return None,
        AssetPeek::Miss => {}
    }

    push_unique_pending(pending, None, key, HighlightRequest::key, || {
        HighlightRequest::Code {
            key,
            language: lang.clone(),
            code: code.clone(),
            theme: theme_name,
        }
    });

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
        AssetPeek::Hit(CachedHighlightValue::Diff(highlighted)) => {
            return DiffHighlightLookup::Ready(highlighted);
        }
        AssetPeek::Hit(_) | AssetPeek::InFlight => return DiffHighlightLookup::Pending,
        AssetPeek::Miss => {}
    }

    if file.total_text_bytes > MAX_HIGHLIGHT_BLOCK_BYTES
        && file.lines[..count]
            .iter()
            .map(|line| line.text.len())
            .sum::<usize>()
            > MAX_HIGHLIGHT_BLOCK_BYTES
    {
        return DiffHighlightLookup::UseChunked;
    }

    push_unique_pending(pending, None, key, HighlightRequest::key, || {
        HighlightRequest::Diff {
            key,
            language: lang,
            lines: Arc::clone(&file.lines),
            line_limit: count,
            theme: theme_name,
        }
    });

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
        AssetPeek::Hit(CachedHighlightValue::Diff(highlighted)) => return Some(highlighted),
        AssetPeek::Hit(_) | AssetPeek::InFlight => return None,
        AssetPeek::Miss => {}
    }

    let chunk_bytes: usize = file.lines[start..end]
        .iter()
        .map(|line| line.text.len())
        .sum();

    if chunk_bytes > MAX_HIGHLIGHT_BLOCK_BYTES {
        return None;
    }

    push_unique_pending(pending, None, key, HighlightRequest::key, || {
        HighlightRequest::DiffChunk {
            key,
            language: lang,
            lines: Arc::clone(&file.lines),
            start_line: start,
            end_line: end,
            theme: theme_name,
        }
    });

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

    if let AssetPeek::Hit(CachedHighlightValue::Code(runs)) =
        HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().peek_status(&key))
    {
        return runs;
    }

    let lease = HIGHLIGHT_ENGINE_STORE.acquire();
    let runs: HighlightedCode = Rc::from(lease.engine().highlight_code(code, language, theme_name));
    let _ = lease.release();

    let val = CachedHighlightValue::Code(Rc::clone(&runs));
    let bytes = val.estimated_bytes();

    HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().insert(key, val, bytes));

    runs
}

fn dispatch_highlight_requests_with_notify(
    requests: Vec<HighlightRequest>,
    cx: &mut App,
    notify: impl FnOnce(&mut AsyncApp) + 'static,
) {
    if requests.is_empty() {
        return;
    }

    let (generation, queued, queued_keys) = HIGHLIGHT_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .claim_requests(requests, HighlightRequest::key)
    });

    if queued.is_empty() {
        return;
    }

    let mut guard = InFlightBatchGuard::new(generation, queued_keys, |batch_gen, keys| {
        HIGHLIGHT_CACHE.with(|cache| cache.borrow_mut().rollback_in_flight(batch_gen, keys));
    });

    cancel_idle_engine_unload();

    let bg_task = cx.background_spawn(async move {
        let lease = HIGHLIGHT_ENGINE_STORE.acquire();

        let finished = queued
            .into_iter()
            .map(|req| lease.engine().execute_request(req))
            .collect::<Vec<_>>();

        let idle_gen = lease.release();
        (finished, idle_gen)
    });

    cx.spawn(async move |cx| {
        let (finished, idle_gen) = bg_task.await;

        HIGHLIGHT_CACHE.with(|cache| {
            cache.borrow_mut().commit_batch(
                generation,
                finished.into_iter().map(|(k, v)| {
                    let cached = CachedHighlightValue::from(v);
                    let bytes = cached.estimated_bytes();
                    (k, cached, bytes)
                }),
            );
        });

        schedule_idle_engine_unload(idle_gen, cx);
        guard.disarm();
        notify(cx);
    })
    .detach();
}

/// Dispatches deduplicated background highlight jobs and notifies `target` once results complete.
pub fn dispatch_highlight_requests<V: 'static>(
    requests: Vec<HighlightRequest>,
    target: WeakEntity<V>,
    cx: &mut App,
) {
    dispatch_highlight_requests_with_notify(requests, cx, move |cx| {
        let _ = target.update(cx, |_view, cx| cx.notify());
    });
}

/// Dispatches deduplicated background highlight jobs and notifies only `view_id` once
/// the batch finishes, avoiding full-window `window.refresh()` invalidation of sibling `PaneSlot`s.
pub fn dispatch_highlight_requests_for_view(
    requests: Vec<HighlightRequest>,
    view_id: EntityId,
    cx: &mut App,
) {
    dispatch_highlight_requests_with_notify(requests, cx, move |cx| {
        cx.update(|cx| cx.notify(view_id));
    });
}

fn make_highlight_key(
    ty: CacheType,
    language: &str,
    theme: EmbeddedThemeName,
    fnv_hash: u64,
    byte_len: usize,
    extra: impl FnOnce(&mut DefaultHasher),
) -> HighlightCacheKey {
    let norm = normalize_language_token(language).unwrap_or(language);
    let mut sip = DefaultHasher::new();
    ty.hash(&mut sip);
    norm.hash(&mut sip);
    extra(&mut sip);
    theme.hash(&mut sip);

    HighlightCacheKey {
        ty,
        sip_hash: sip.finish(),
        fnv_hash,
        byte_len,
        theme,
    }
}

fn make_code_key_with_digest(
    language: &str,
    code: &str,
    digest: Option<ContentDigest>,
    theme: EmbeddedThemeName,
) -> HighlightCacheKey {
    let norm = normalize_language_token(language).unwrap_or(language);
    let digest = digest.unwrap_or_else(|| ContentDigest::of_str(code));
    let mut fnv = FNV_OFFSET_BASIS;
    fnv_mix(&mut fnv, norm.as_bytes());
    fnv_mix(&mut fnv, &[0xff]);
    fnv_mix(&mut fnv, &digest.fnv_hash.to_le_bytes());

    make_highlight_key(CacheType::Code, language, theme, fnv, code.len(), |sip| {
        digest.sip_hash.hash(sip);
    })
}

fn make_diff_key(
    language: &str,
    content_hash: u64,
    count: usize,
    theme: EmbeddedThemeName,
) -> HighlightCacheKey {
    make_highlight_key(
        CacheType::Diff,
        language,
        theme,
        content_hash,
        count,
        |sip| {
            content_hash.hash(sip);
            count.hash(sip);
        },
    )
}

fn make_diff_chunk_key(
    language: &str,
    content_hash: u64,
    start_line: usize,
    end_line: usize,
    theme: EmbeddedThemeName,
) -> HighlightCacheKey {
    make_highlight_key(
        CacheType::DiffChunk,
        language,
        theme,
        content_hash ^ ((start_line as u64).rotate_left(17)),
        end_line.saturating_sub(start_line),
        |sip| {
            content_hash.hash(sip);
            start_line.hash(sip);
            end_line.hash(sip);
        },
    )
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

fn syntect_style_to_gpui(style: SyntectStyle) -> HighlightStyle {
    let fg = style.foreground;

    let color: Hsla = Rgba {
        r: f32::from(fg.r) / 255.0,
        g: f32::from(fg.g) / 255.0,
        b: f32::from(fg.b) / 255.0,
        a: f32::from(fg.a) / 255.0,
    }
    .into();

    HighlightStyle {
        color: Some(color),
        font_weight: style
            .font_style
            .contains(SyntectFontStyle::BOLD)
            .then_some(FontWeight::SEMIBOLD),
        font_style: style
            .font_style
            .contains(SyntectFontStyle::ITALIC)
            .then_some(FontStyle::Italic),
        ..HighlightStyle::default()
    }
}

#[cfg(test)]
mod tests {
    use gpui::SharedString;
    use nmd_protocol::chat::{ToolDiff, ToolDiffChangeType};
    use nmd_ui::Theme;
    use two_face::theme::EmbeddedThemeName;

    use super::*;
    use crate::diff_stats::compute_tool_diff_summary;

    #[test]
    fn diff_highlight_key_uses_content_hash_and_skips_oversized_expanded_diffs() {
        let k1 = make_diff_key("rs", 100, 10, EmbeddedThemeName::Github);
        assert_ne!(k1, make_diff_key("rs", 200, 10, EmbeddedThemeName::Github));
        assert_ne!(k1, make_diff_key("rs", 100, 20, EmbeddedThemeName::Github));
        assert_ne!(k1, make_diff_key("ts", 100, 10, EmbeddedThemeName::Github));

        let huge_lines: Vec<String> = (0..1_500)
            .map(|idx| format!("let line_{idx:04} = \"{}\";", "x".repeat(120)))
            .collect();

        let summary = compute_tool_diff_summary(&ToolDiff {
            path: "src/huge_hl.rs".to_string(),
            old_text: None,
            new_text: huge_lines.join("\n"),
            change_type: Some(ToolDiffChangeType::Added),
            truncated: None,
            precomputed: None,
        });
        assert!(summary.total_text_bytes > MAX_HIGHLIGHT_BLOCK_BYTES);

        let theme = Theme::default_dark();
        let mut pending = Vec::new();
        assert!(matches!(
            peek_or_queue_diff_highlight(&summary, summary.lines.len(), &theme, &mut pending),
            DiffHighlightLookup::UseChunked
        ));
        assert!(pending.is_empty());

        assert!(matches!(
            peek_or_queue_diff_highlight(&summary, 160, &theme, &mut pending),
            DiffHighlightLookup::Pending
        ));
        assert_eq!(pending.len(), 1);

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
    fn syntax_highlight_enforces_streaming_size_bounds_theme_mapping_and_lru_caps() {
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
        assert!(pending.is_empty());

        let huge_code =
            SharedString::from("let x = 1;\n".repeat((MAX_HIGHLIGHT_BLOCK_BYTES / 10) + 64));
        assert!(huge_code.len() > MAX_HIGHLIGHT_BLOCK_BYTES);
        assert!(
            peek_or_queue_code_highlight(Some(&lang), &huge_code, true, &light_theme, &mut pending)
                .is_none()
        );
        assert!(pending.is_empty());

        let theme_name = resolve_syntax_theme(&dark_theme);
        let runs = highlight_code_blocking("rust", sample.as_ref(), theme_name);
        assert!(!runs.is_empty());

        for (range, _) in runs.iter() {
            assert!(range.start < range.end && range.end <= sample.len());
            assert!(sample.is_char_boundary(range.start) && sample.is_char_boundary(range.end));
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
                .all(|(range, _)| range.end <= long_start || range.start >= long_end)
        );

        clear_highlight_cache();

        for idx in 0..(MAX_HIGHLIGHT_CACHE_ENTRIES + 30) {
            let _ = highlight_code_blocking(
                "rust",
                &format!("pub const VALUE_{idx}: usize = {idx};"),
                theme_name,
            );
        }

        let stats = highlight_cache_stats();
        assert_eq!(stats.entries, MAX_HIGHLIGHT_CACHE_ENTRIES);
        assert!(stats.total_bytes <= MAX_HIGHLIGHT_CACHE_BYTES);
    }

    #[test]
    fn highlight_engine_store_unloads_only_when_idle_and_reloads_on_demand() {
        let store = HighlightEngineStore::new();
        assert!(!store.is_loaded());

        let theme_name = EmbeddedThemeName::OneHalfDark;
        let sample = "pub fn add(a: usize, b: usize) -> usize { a + b }";

        let lease_a = store.acquire();
        let lease_b = store.acquire();
        assert!(store.is_loaded());

        let first_runs = lease_a.engine().highlight_code(sample, "rust", theme_name);
        assert!(!first_runs.is_empty());

        let gen_after_a = lease_a.release();
        assert!(store.unload_if_idle(gen_after_a).is_none());
        assert!(store.is_loaded());

        let gen_after_b = lease_b.release();
        assert!(store.unload_if_idle(gen_after_a).is_none());
        assert!(store.is_loaded());

        let evicted = store.unload_if_idle(gen_after_b);
        assert!(evicted.is_some());
        assert!(!store.is_loaded());
        drop(evicted);

        let lease_c = store.acquire();
        assert!(store.is_loaded());
        let second_runs = lease_c.engine().highlight_code(sample, "rust", theme_name);
        assert_eq!(second_runs.len(), first_runs.len());

        let gen_after_c = lease_c.release();
        assert!(store.unload_if_idle(gen_after_c).is_some());
        assert!(!store.is_loaded());
    }

    #[test]
    fn highlight_engine_lease_drop_releases_active_count() {
        let store = HighlightEngineStore::new();

        {
            let lease = store.acquire();
            assert!(store.is_loaded());
            let _ = lease
                .engine()
                .highlight_code("const x = 1;", "ts", EmbeddedThemeName::Github);
        }

        let current_gen = store.slot.lock().idle_gen;
        assert!(store.unload_if_idle(current_gen).is_some());
        assert!(!store.is_loaded());
    }
}
