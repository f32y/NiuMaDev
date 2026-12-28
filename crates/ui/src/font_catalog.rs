//! Background system font discovery, normalization, curated presets, and process-wide caching.

use std::rc::Rc;

use gpui::{App, AppContext, Global, SharedString, Task};

const CURATED_PROSE: &str = "SF Pro Text,SF Pro Display,PingFang SC,Hiragino Sans GB,Inter,Helvetica Neue,Segoe UI Variable Text,Segoe UI,Microsoft YaHei,Noto Sans SC,Georgia,Cascadia Mono,Consolas,SF Mono,Menlo,JetBrains Mono";
const CURATED_UI: &str = "Segoe UI Variable Text,Segoe UI,SF Pro Text,SF Pro Display,Inter,PingFang SC,Hiragino Sans GB,Microsoft YaHei,Noto Sans SC,Helvetica Neue,Arial";
const CURATED_MONO: &str = "Cascadia Mono,Cascadia Code,Consolas,SF Mono,Menlo,JetBrains Mono,Fira Code,IBM Plex Mono,Source Code Pro,Courier New";

#[cfg(target_os = "macos")]
const FALLBACK_PROSE: &str = "SF Pro Text,PingFang SC,Helvetica Neue,Georgia,Menlo";

#[cfg(windows)]
const FALLBACK_PROSE: &str =
    "Segoe UI Variable Text,Segoe UI,Microsoft YaHei UI,Georgia,Cascadia Mono";

#[cfg(not(any(target_os = "macos", windows)))]
const FALLBACK_PROSE: &str = "Inter,Noto Sans,DejaVu Sans,Georgia,JetBrains Mono";

const FALLBACK_UI: &str = "Segoe UI Variable Text,Segoe UI,SF Pro Text,PingFang SC,Inter";
const FALLBACK_MONO: &str = "Cascadia Mono,Consolas,SF Mono,Menlo,JetBrains Mono";

/// Controls which curated recommendations appear in a [`crate::FontSelect`] dropdown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FontSelectPreset {
    #[default]
    Prose,
    Ui,
    Monospace,
}

impl FontSelectPreset {
    pub(crate) const fn csvs(self) -> (&'static str, &'static str) {
        match self {
            Self::Prose => (CURATED_PROSE, FALLBACK_PROSE),
            Self::Ui => (CURATED_UI, FALLBACK_UI),
            Self::Monospace => (CURATED_MONO, FALLBACK_MONO),
        }
    }
}

/// Single normalized system font entry with a precomputed lowercase key for fast search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemFontEntry {
    pub name: SharedString,
    pub search_key: String,
}

impl SystemFontEntry {
    pub(crate) fn new(name: impl Into<SharedString>) -> Self {
        let name = name.into();
        let search_key = name.to_lowercase();
        Self { name, search_key }
    }
}

/// Process-wide immutable snapshot of installed system fonts prepared on a background thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemFontCatalog {
    pub recommended: Vec<SystemFontEntry>,
    pub all: Vec<SystemFontEntry>,
}

impl SystemFontCatalog {
    /// Normalizes raw platform font names into a deduplicated, case-insensitively sorted catalog.
    pub fn from_font_names(raw_names: Vec<String>) -> Self {
        let mut all: Vec<SystemFontEntry> = raw_names
            .into_iter()
            .filter_map(|raw| {
                let t = raw.trim();
                (!t.is_empty() && !t.starts_with('.')).then(|| SystemFontEntry::new(t.to_string()))
            })
            .collect();

        all.sort_unstable_by(|a, b| {
            a.search_key
                .cmp(&b.search_key)
                .then_with(|| a.name.cmp(&b.name))
        });

        all.dedup_by(|a, b| a.name == b.name);
        let recommended = intersect_curated(&all, CURATED_PROSE);
        Self { recommended, all }
    }

    pub fn contains_case_insensitive(&self, family: &str) -> bool {
        let needle = family.trim().to_lowercase();
        !needle.is_empty()
            && self
                .all
                .binary_search_by(|e| e.search_key.as_str().cmp(needle.as_str()))
                .is_ok()
    }
}

pub(crate) fn intersect_curated(
    all: &[SystemFontEntry],
    curated_csv: &str,
) -> Vec<SystemFontEntry> {
    curated_csv
        .split(',')
        .filter_map(|candidate| {
            let key = candidate.to_lowercase();
            let pos = all.partition_point(|e| e.search_key.as_str() < key.as_str());
            all.get(pos).filter(|e| e.search_key == key).cloned()
        })
        .collect()
}

/// Global cache holding the background-loaded system font catalog for the lifetime of the app.
#[derive(Default)]
pub struct SystemFontCatalogStore {
    catalog: Option<Rc<SystemFontCatalog>>,
    loading: bool,
    generation: u64,
    load_task: Option<Task<()>>,
}

impl Global for SystemFontCatalogStore {}

/// Ensures system font enumeration has been triggered on a background thread.
/// Calls are idempotent while already loading or loaded unless `force` is true.
pub fn ensure_system_fonts_loaded(cx: &mut App, force: bool) {
    let store = cx.default_global::<SystemFontCatalogStore>();

    if !force && (store.loading || store.catalog.is_some()) {
        return;
    }

    store.generation = store.generation.wrapping_add(1);
    store.loading = true;
    store.load_task = None;
    let generation = store.generation;
    let text_system = cx.text_system().clone();

    let task = cx.spawn(async move |cx| {
        let catalog = cx
            .background_spawn(async move {
                SystemFontCatalog::from_font_names(text_system.all_font_names())
            })
            .await;
        let catalog = Rc::new(catalog);

        cx.update_global::<SystemFontCatalogStore, _>(|store, _| {
            if store.generation == generation {
                store.catalog = Some(catalog);
                store.loading = false;
            }
        });
    });

    let store = cx.default_global::<SystemFontCatalogStore>();

    if store.generation == generation {
        store.load_task = Some(task);
    }
}

/// Replaces the cached system font catalog synchronously (useful for deterministic tests).
pub fn set_system_font_catalog(names: Vec<String>, cx: &mut App) {
    let catalog = Rc::new(SystemFontCatalog::from_font_names(names));
    let store = cx.default_global::<SystemFontCatalogStore>();
    store.generation = store.generation.wrapping_add(1);
    store.load_task = None;
    store.loading = false;
    store.catalog = Some(catalog);
}

/// Returns the current cached system font catalog snapshot and whether a background scan is active.
pub fn system_font_catalog_snapshot(cx: &App) -> (Option<Rc<SystemFontCatalog>>, bool) {
    cx.try_global::<SystemFontCatalogStore>()
        .map(|s| (s.catalog.clone(), s.loading))
        .unwrap_or((None, false))
}
