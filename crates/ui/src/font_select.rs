use std::rc::Rc;

use gpui::{
    Anchor, App, AppContext, BorrowAppContext, Context, CursorStyle, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable, FontWeight, Global, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Pixels, Render, ScrollStrategy, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, UniformListScrollHandle, Window,
    anchored, deferred, div, point, px, uniform_list,
};

use crate::assets::IconName;
use crate::button::IconButton;
use crate::icon::{Icon, Spinner};
use crate::labels::{ActiveUiLabels, UiLabels};
use crate::overlay_host::OVERLAY_PRIORITY_SELECT;
use crate::overlay_transition::{AnimatedPresence, OverlayMotion, overlay_surface_transition};
use crate::popover_menu::popover_surface_div;
use crate::scrollbar::Scrollbar;
use crate::select::SelectAlign;
use crate::styled_ext::{Disableable, UiSize};
use crate::text_buffer::TextInputEvent;
use crate::text_input::TextInputView;
use crate::theme::{ActiveTheme, Theme};
use crate::tooltip::tooltip_text;

const FONT_ROW_HEIGHT: f32 = 32.0;
const MAX_VISIBLE_ROWS: usize = 8;

/// Ordered curated chat fonts intersected with installed system fonts.
const CURATED_FONT_FAMILIES: &[&str] = &[
    "SF Pro Text",
    "SF Pro Display",
    "PingFang SC",
    "Hiragino Sans GB",
    "Inter",
    "Helvetica Neue",
    "Segoe UI Variable Text",
    "Segoe UI",
    "Microsoft YaHei",
    "Noto Sans SC",
    "Georgia",
    "Cascadia Mono",
    "Consolas",
    "SF Mono",
    "Menlo",
    "JetBrains Mono",
];

/// Curated recommendations for the UI font picker.
const CURATED_UI_FONT_FAMILIES: &[&str] = &[
    "Segoe UI Variable Text",
    "Segoe UI",
    "SF Pro Text",
    "SF Pro Display",
    "Inter",
    "PingFang SC",
    "Hiragino Sans GB",
    "Microsoft YaHei",
    "Noto Sans SC",
    "Helvetica Neue",
    "Arial",
];

/// Curated recommendations for the monospace font picker.
const CURATED_MONO_FONT_FAMILIES: &[&str] = &[
    "Cascadia Mono",
    "Cascadia Code",
    "Consolas",
    "SF Mono",
    "Menlo",
    "JetBrains Mono",
    "Fira Code",
    "IBM Plex Mono",
    "Source Code Pro",
    "Courier New",
];

/// Fallback curated subset shown immediately while background font discovery is still running
/// or when the host text system reports no families (for example in headless tests).
#[cfg(target_os = "macos")]
const FALLBACK_FONT_FAMILIES: &[&str] = &[
    "SF Pro Text",
    "PingFang SC",
    "Helvetica Neue",
    "Georgia",
    "Menlo",
];

#[cfg(windows)]
const FALLBACK_FONT_FAMILIES: &[&str] = &[
    "Segoe UI Variable Text",
    "Segoe UI",
    "Microsoft YaHei UI",
    "Georgia",
    "Cascadia Mono",
];

#[cfg(not(any(target_os = "macos", windows)))]
const FALLBACK_FONT_FAMILIES: &[&str] = &[
    "Inter",
    "Noto Sans",
    "DejaVu Sans",
    "Georgia",
    "JetBrains Mono",
];

const FALLBACK_UI_FONT_FAMILIES: &[&str] = &[
    "Segoe UI Variable Text",
    "Segoe UI",
    "SF Pro Text",
    "PingFang SC",
    "Inter",
];

const FALLBACK_MONO_FONT_FAMILIES: &[&str] = &[
    "Cascadia Mono",
    "Consolas",
    "SF Mono",
    "Menlo",
    "JetBrains Mono",
];

/// Controls which curated recommendations appear in a [`FontSelect`] dropdown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FontSelectPreset {
    #[default]
    Prose,
    Ui,
    Monospace,
}

impl FontSelectPreset {
    fn curated_families(self) -> &'static [&'static str] {
        match self {
            Self::Prose => CURATED_FONT_FAMILIES,
            Self::Ui => CURATED_UI_FONT_FAMILIES,
            Self::Monospace => CURATED_MONO_FONT_FAMILIES,
        }
    }

    fn fallback_families(self) -> &'static [&'static str] {
        match self {
            Self::Prose => FALLBACK_FONT_FAMILIES,
            Self::Ui => FALLBACK_UI_FONT_FAMILIES,
            Self::Monospace => FALLBACK_MONO_FONT_FAMILIES,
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
    fn new(name: impl Into<SharedString>) -> Self {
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
    /// Normalizes raw platform font names into a clean, deduplicated, case-insensitively sorted catalog.
    /// Hidden system aliases starting with `.` (such as `.AppleSystemUIFont`) are excluded.
    pub fn from_font_names(raw_names: Vec<String>) -> Self {
        let mut all: Vec<SystemFontEntry> = raw_names
            .into_iter()
            .filter_map(|raw| {
                let trimmed = raw.trim();

                if trimmed.is_empty() || trimmed.starts_with('.') {
                    None
                } else {
                    Some(SystemFontEntry::new(trimmed.to_string()))
                }
            })
            .collect();

        all.sort_unstable_by(|a, b| {
            a.search_key
                .cmp(&b.search_key)
                .then_with(|| a.name.cmp(&b.name))
        });

        all.dedup_by(|a, b| a.name == b.name);

        let mut recommended = Vec::new();

        for &candidate in CURATED_FONT_FAMILIES {
            let key = candidate.to_lowercase();
            let pos = all.partition_point(|entry| entry.search_key.as_str() < key.as_str());

            if let Some(entry) = all.get(pos)
                && entry.search_key == key
            {
                recommended.push(entry.clone());
            }
        }

        Self { recommended, all }
    }

    pub fn contains_case_insensitive(&self, family: &str) -> bool {
        let needle = family.trim().to_lowercase();

        if needle.is_empty() {
            return false;
        }

        self.all
            .binary_search_by(|entry| entry.search_key.as_str().cmp(needle.as_str()))
            .is_ok()
    }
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
    if !cx.has_global::<SystemFontCatalogStore>() {
        cx.set_global(SystemFontCatalogStore::default());
    }

    let generation = cx.update_global::<SystemFontCatalogStore, _>(|store, _cx| {
        if !force && (store.loading || store.catalog.is_some()) {
            return None;
        }

        store.generation = store.generation.wrapping_add(1);
        store.loading = true;
        store.load_task = None;

        Some(store.generation)
    });

    let Some(generation) = generation else {
        return;
    };

    let text_system = cx.text_system().clone();

    let task = cx.spawn(async move |cx| {
        let catalog = cx
            .background_spawn(async move {
                let raw_names = text_system.all_font_names();

                SystemFontCatalog::from_font_names(raw_names)
            })
            .await;

        let catalog = Rc::new(catalog);

        cx.update_global::<SystemFontCatalogStore, _>(|store, _cx| {
            if store.generation == generation {
                store.catalog = Some(catalog);
                store.loading = false;
            }
        });
    });

    cx.update_global::<SystemFontCatalogStore, _>(|store, _cx| {
        if store.generation == generation {
            store.load_task = Some(task);
        }
    });
}

/// Replaces the cached system font catalog synchronously (useful for deterministic tests).
pub fn set_system_font_catalog(names: Vec<String>, cx: &mut App) {
    if !cx.has_global::<SystemFontCatalogStore>() {
        cx.set_global(SystemFontCatalogStore::default());
    }

    let catalog = Rc::new(SystemFontCatalog::from_font_names(names));

    cx.update_global::<SystemFontCatalogStore, _>(|store, _cx| {
        store.generation = store.generation.wrapping_add(1);
        store.load_task = None;
        store.loading = false;
        store.catalog = Some(catalog);
    });
}

/// Returns the current cached system font catalog snapshot and whether a background scan is active.
pub fn system_font_catalog_snapshot(cx: &App) -> (Option<Rc<SystemFontCatalog>>, bool) {
    cx.try_global::<SystemFontCatalogStore>()
        .map(|store| (store.catalog.clone(), store.loading))
        .unwrap_or((None, false))
}

/// Font selection choice distinguishing the platform default from an explicit family name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontChoice {
    SystemDefault,
    Family(SharedString),
}

impl FontChoice {
    pub fn from_option(family: Option<SharedString>) -> Self {
        match family {
            Some(family) => Self::Family(family),
            None => Self::SystemDefault,
        }
    }

    pub fn into_option(self) -> Option<SharedString> {
        match self {
            Self::SystemDefault => None,
            Self::Family(family) => Some(family),
        }
    }
}

/// Events emitted by [`FontSelect`] when selection, hover preview, or open state changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontSelectEvent {
    /// User committed a font choice (`None` = System Default).
    Select(Option<SharedString>),
    /// Live preview changed (`None` = no preview override, `Some(choice)` = previewing `choice`).
    PreviewChanged(Option<FontChoice>),
    /// Popover open state changed.
    OpenChanged(bool),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum FontPickerRow {
    SectionHeader(SharedString),
    LoadingIndicator,
    Option {
        family: Option<SharedString>,
        label: SharedString,
        badge: Option<SharedString>,
    },
}

impl FontPickerRow {
    fn is_selectable(&self) -> bool {
        matches!(self, Self::Option { .. })
    }

    fn option_choice(&self) -> Option<FontChoice> {
        match self {
            Self::Option { family, .. } => Some(FontChoice::from_option(family.clone())),
            Self::SectionHeader(_) | Self::LoadingIndicator => None,
        }
    }
}

/// Searchable, virtualized capsule font dropdown backed by async background system font discovery.
pub struct FontSelect {
    id: SharedString,
    focus_handle: FocusHandle,
    search_input: Entity<TextInputView>,
    scroll_handle: UniformListScrollHandle,
    selected: Option<SharedString>,
    preset: FontSelectPreset,
    default_font_name: Option<SharedString>,
    open_presence: AnimatedPresence<()>,
    query: String,
    rows: Vec<FontPickerRow>,
    highlighted_row: Option<usize>,
    hovered_row: Option<usize>,
    preview_font: Option<FontChoice>,
    pending_restore_focus: bool,
    disabled: bool,
    align: SelectAlign,
    min_width: Pixels,
    menu_width: Pixels,
    priority: usize,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FontSelectEvent> for FontSelect {}

impl Focusable for FontSelect {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl FontSelect {
    pub fn new(
        id: impl Into<SharedString>,
        selected: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        if !cx.has_global::<SystemFontCatalogStore>() {
            cx.set_global(SystemFontCatalogStore::default());
        }

        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(cx.ui_labels().font_search_placeholder.clone())
        });

        let input_sub =
            cx.subscribe(
                &search_input,
                |this, _input, event: &TextInputEvent, cx| match event {
                    TextInputEvent::Changed(value) => {
                        this.query = value.to_string();
                        this.hovered_row = None;

                        this.rebuild_rows(cx);

                        this.highlighted_row = this.first_selectable_row();

                        if let Some(idx) = this.highlighted_row {
                            this.scroll_handle.scroll_to_item(idx, ScrollStrategy::Top);

                            if let Some(choice) =
                                this.rows.get(idx).and_then(FontPickerRow::option_choice)
                            {
                                this.set_preview(Some(choice), cx);
                            }
                        } else {
                            this.set_preview(None, cx);
                        }

                        cx.notify();
                    }
                    TextInputEvent::Submit(_) => {
                        this.commit_highlighted(cx);
                    }
                    TextInputEvent::Escape => {
                        this.pending_restore_focus = true;

                        this.close(cx);
                    }
                },
            );

        let catalog_sub = cx.observe_global::<SystemFontCatalogStore>(|this, cx| {
            if !this.open_presence.is_mounted() {
                return;
            }

            this.rebuild_rows(cx);

            if this
                .highlighted_row
                .is_none_or(|idx| !this.rows.get(idx).is_some_and(FontPickerRow::is_selectable))
            {
                this.highlighted_row = this
                    .selected_row_index()
                    .or_else(|| this.first_selectable_row());
            }

            cx.notify();
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());

        let input_for_locale = search_input.clone();

        let locale_sub = cx.observe_global::<UiLabels>(move |this, cx| {
            let placeholder = cx.ui_labels().font_search_placeholder.clone();

            input_for_locale.update(cx, |input, cx| {
                input.set_placeholder(placeholder, cx);
            });

            if this.open_presence.is_mounted() {
                this.rebuild_rows(cx);
            }

            cx.notify();
        });

        Self {
            id: id.into(),
            focus_handle: cx.focus_handle(),
            search_input,
            scroll_handle: UniformListScrollHandle::new(),
            selected,
            preset: FontSelectPreset::Prose,
            default_font_name: None,
            open_presence: AnimatedPresence::closed(),
            query: String::new(),
            rows: Vec::new(),
            highlighted_row: None,
            hovered_row: None,
            preview_font: None,
            pending_restore_focus: false,
            disabled: false,
            align: SelectAlign::Right,
            min_width: px(184.0),
            menu_width: px(280.0),
            priority: OVERLAY_PRIORITY_SELECT,
            _subscriptions: vec![input_sub, catalog_sub, theme_sub, locale_sub],
        }
    }

    pub fn align(mut self, align: SelectAlign) -> Self {
        self.align = align;

        self
    }

    pub fn preset(mut self, preset: FontSelectPreset) -> Self {
        self.preset = preset;

        self
    }

    pub fn default_font_name(mut self, name: impl Into<SharedString>) -> Self {
        self.default_font_name = Some(name.into());

        self
    }

    pub fn min_width(mut self, width: Pixels) -> Self {
        self.min_width = width;

        self
    }

    pub fn menu_width(mut self, width: Pixels) -> Self {
        self.menu_width = width;

        self
    }

    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;

        self
    }

    pub fn is_open(&self) -> bool {
        self.open_presence.is_open()
    }

    pub fn set_selected(&mut self, selected: Option<SharedString>, cx: &mut Context<Self>) {
        if self.selected == selected {
            return;
        }

        self.selected = selected;

        if self.open_presence.is_mounted() {
            self.rebuild_rows(cx);
        }

        cx.notify();
    }

    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled || self.open_presence.is_open() {
            return;
        }

        ensure_system_fonts_loaded(cx, false);

        self.query.clear();

        self.hovered_row = None;
        self.pending_restore_focus = false;

        self.search_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        self.open_presence.open((), cx);
        self.rebuild_rows(cx);

        let initial_row = self
            .selected_row_index()
            .or_else(|| self.first_selectable_row());

        self.highlighted_row = initial_row;

        if let Some(idx) = initial_row {
            self.scroll_handle
                .scroll_to_item(idx, ScrollStrategy::Center);
        }

        let input_focus = self.search_input.read(cx).focus_handle(cx);

        window.focus(&input_focus, cx);

        cx.emit(FontSelectEvent::OpenChanged(true));
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        let was_open = self.open_presence.is_open();

        self.hovered_row = None;

        self.set_preview(None, cx);

        if !was_open {
            return;
        }

        self.query.clear();

        self.search_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        self.open_presence.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.open_presence,
            cx,
        );

        cx.emit(FontSelectEvent::OpenChanged(false));
    }

    pub fn close_immediately(&mut self, cx: &mut Context<Self>) {
        let was_open = self.open_presence.is_open();

        self.hovered_row = None;

        self.set_preview(None, cx);
        self.query.clear();
        self.rows.clear();

        self.search_input.update(cx, |input, cx| {
            input.set_value("", cx);
        });

        self.open_presence.close_immediately(cx);

        if was_open {
            cx.emit(FontSelectEvent::OpenChanged(false));
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_search_query_for_test(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        let query = query.into();

        self.query = query.clone();
        self.hovered_row = None;

        self.search_input.update(cx, |input, cx| {
            input.set_value(&query, cx);
        });

        self.rebuild_rows(cx);

        self.highlighted_row = self.first_selectable_row();

        cx.notify();
    }

    #[cfg(test)]
    fn visible_option_names_for_test(&self) -> Vec<Option<String>> {
        self.rows
            .iter()
            .filter_map(|row| match row {
                FontPickerRow::Option { family, .. } => {
                    Some(family.as_ref().map(ToString::to_string))
                }
                FontPickerRow::SectionHeader(_) | FontPickerRow::LoadingIndicator => None,
            })
            .collect()
    }

    fn set_preview(&mut self, next: Option<FontChoice>, cx: &mut Context<Self>) {
        if self.preview_font == next {
            return;
        }

        self.preview_font = next.clone();

        cx.emit(FontSelectEvent::PreviewChanged(next));
    }

    fn select_option(&mut self, family: Option<SharedString>, cx: &mut Context<Self>) {
        self.selected = family.clone();
        self.pending_restore_focus = true;

        cx.emit(FontSelectEvent::Select(family));

        self.close(cx);
    }

    fn commit_highlighted(&mut self, cx: &mut Context<Self>) {
        let target_idx = self
            .highlighted_row
            .filter(|&idx| self.rows.get(idx).is_some_and(FontPickerRow::is_selectable))
            .or_else(|| self.first_selectable_row());

        let Some(choice) = target_idx
            .and_then(|idx| self.rows.get(idx))
            .and_then(FontPickerRow::option_choice)
        else {
            return;
        };

        self.select_option(choice.into_option(), cx);
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.rows.len();

        if len == 0 {
            self.highlighted_row = None;

            return;
        }

        let step: isize = if delta >= 0 { 1 } else { -1 };

        let mut remaining = delta.unsigned_abs().max(1);

        let mut cursor = match self.highlighted_row {
            Some(cur) if cur < len => cur,
            _ if step > 0 => len - 1,
            _ => 0,
        };

        let mut next_row = None;

        while remaining > 0 {
            let mut found = None;

            for _ in 0..len {
                cursor = (cursor as isize + step).rem_euclid(len as isize) as usize;

                if self.rows[cursor].is_selectable() {
                    found = Some(cursor);

                    break;
                }
            }

            let Some(hit) = found else {
                self.highlighted_row = None;

                return;
            };

            next_row = Some(hit);
            remaining -= 1;
        }

        let Some(next_row) = next_row else {
            return;
        };

        self.highlighted_row = Some(next_row);
        self.hovered_row = None;

        self.scroll_handle
            .scroll_to_item(next_row, ScrollStrategy::Nearest);

        if let Some(choice) = self
            .rows
            .get(next_row)
            .and_then(FontPickerRow::option_choice)
        {
            self.set_preview(Some(choice), cx);
        }

        cx.notify();
    }

    fn first_selectable_row(&self) -> Option<usize> {
        self.rows.iter().position(FontPickerRow::is_selectable)
    }

    fn selected_row_index(&self) -> Option<usize> {
        self.rows.iter().position(|row| match row {
            FontPickerRow::Option { family, .. } => font_option_matches(&self.selected, family),
            FontPickerRow::SectionHeader(_) | FontPickerRow::LoadingIndicator => false,
        })
    }

    fn rebuild_rows(&mut self, cx: &App) {
        let (catalog, loading) = system_font_catalog_snapshot(cx);
        let default_label = self.default_option_label(cx);

        self.rows = build_font_picker_rows(
            catalog.as_deref(),
            loading,
            self.selected.as_ref(),
            &self.query,
            self.preset,
            default_label,
            cx,
        );
    }

    fn default_option_label(&self, cx: &App) -> SharedString {
        let labels = cx.ui_labels();

        match &self.default_font_name {
            Some(name) => labels.format_font_default_with_name(name.as_ref()),
            None => labels.font_system_default.clone(),
        }
    }
}

impl Disableable for FontSelect {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl Render for FontSelect {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open_presence.is_mounted() && !self.rows.is_empty() {
            self.rows.clear();
        }

        if self.pending_restore_focus {
            self.pending_restore_focus = false;

            window.focus(&self.focus_handle, cx);
        }

        let theme = cx.theme();
        let is_open = self.open_presence.is_open();
        let is_mounted = self.open_presence.is_mounted();
        let (_, loading) = system_font_catalog_snapshot(cx);

        let selected_label = self
            .selected
            .clone()
            .unwrap_or_else(|| self.default_option_label(cx));

        let trigger_bg = if is_open {
            theme.bg_control_hover
        } else {
            theme.bg_control
        };

        let hover_bg = theme.bg_control_hover;
        let trigger_debug_id = self.id.clone();

        let mut trigger = div()
            .id(self.id.clone())
            .debug_selector(move || trigger_debug_id.to_string())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .min_w(self.min_width)
            .max_w(px(240.0))
            .h(px(32.0))
            .pl(px(14.0))
            .pr(px(11.0))
            .rounded_full()
            .bg(trigger_bg)
            .text_size(px(13.0))
            .text_color(if self.disabled {
                theme.fg_muted
            } else {
                theme.fg_primary
            })
            .flex_shrink_0()
            .child(div().flex_1().min_w_0().truncate().child(selected_label))
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .color(theme.fg_muted),
            );

        if self.disabled {
            trigger = trigger
                .opacity(0.48)
                .cursor(CursorStyle::OperationNotAllowed);
        } else {
            trigger = trigger.cursor_pointer().hover(move |s| s.bg(hover_bg));

            if !is_open {
                trigger = trigger.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event, window, cx| {
                        cx.stop_propagation();

                        this.open(window, cx);
                    }),
                );
            }
        }

        let mut root = div().track_focus(&self.focus_handle).flex().flex_col();

        root = match self.align {
            SelectAlign::Left => root.items_start(),
            SelectAlign::Right => root.items_end(),
        };

        root = root.child(trigger);

        if is_mounted && !self.disabled {
            let row_count = self.rows.len();

            let list_height = px((row_count.min(MAX_VISIBLE_ROWS) as f32) * FONT_ROW_HEIGHT)
                .max(px(FONT_ROW_HEIGHT * 2.0));

            let refresh_slot = if loading {
                div()
                    .size(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .child(Spinner::new().size(px(13.0)))
                    .into_any_element()
            } else {
                let refresh_tooltip = cx.ui_labels().font_refresh.clone();

                IconButton::new(
                    (ElementId::from(self.id.clone()), "refresh"),
                    IconName::RefreshCw,
                )
                .size(UiSize::Xs)
                .ghost()
                .tooltip(tooltip_text(refresh_tooltip))
                .on_click(|_event, _window, cx| {
                    ensure_system_fonts_loaded(cx, true);
                })
                .into_any_element()
            };

            let header = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(2.0))
                .pb(px(6.0))
                .child(div().flex_1().min_w_0().child(self.search_input.clone()))
                .child(refresh_slot);

            let list_area = if row_count == 0 {
                div()
                    .w_full()
                    .h(px(88.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(cx.ui_labels().font_no_results.clone())
                    .into_any_element()
            } else {
                let entity = cx.entity();
                let list_id = (ElementId::from(self.id.clone()), "font-list");
                let base_scroll = self.scroll_handle.0.borrow().base_handle.clone();

                let virtual_list = uniform_list(list_id, row_count, move |range, _window, cx| {
                    let view = entity.read(cx);
                    let theme = cx.theme();
                    let row_hover_bg = theme.bg_control;

                    range
                        .map(|index| {
                            let Some(row) = view.rows.get(index) else {
                                return div().h(px(FONT_ROW_HEIGHT)).into_any_element();
                            };

                            match row {
                                FontPickerRow::SectionHeader(title) => div()
                                    .h(px(FONT_ROW_HEIGHT))
                                    .w_full()
                                    .px(px(10.0))
                                    .pb(px(4.0))
                                    .flex()
                                    .items_end()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_muted)
                                    .child(title.clone())
                                    .into_any_element(),
                                FontPickerRow::LoadingIndicator => div()
                                    .h(px(FONT_ROW_HEIGHT))
                                    .w_full()
                                    .px(px(10.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .text_size(px(12.0))
                                    .text_color(theme.fg_muted)
                                    .child(Spinner::new().size(px(12.0)))
                                    .child(cx.ui_labels().font_loading.clone())
                                    .into_any_element(),
                                FontPickerRow::Option {
                                    family,
                                    label,
                                    badge,
                                } => {
                                    let is_selected = font_option_matches(&view.selected, family);
                                    let is_highlighted = view.highlighted_row == Some(index);
                                    let family_click = family.clone();
                                    let family_hover = family.clone();
                                    let entity_click = entity.clone();
                                    let entity_hover = entity.clone();

                                    let mut trailing =
                                        div().flex().items_center().gap(px(6.0)).flex_shrink_0();

                                    if let Some(badge_text) = badge {
                                        trailing = trailing.child(
                                            div()
                                                .px(px(6.0))
                                                .py(px(1.0))
                                                .rounded_full()
                                                .bg(theme.bg_control_hover)
                                                .text_size(px(10.0))
                                                .text_color(theme.fg_muted)
                                                .child(badge_text.clone()),
                                        );
                                    }

                                    if is_selected {
                                        trailing = trailing.child(
                                            Icon::new(IconName::Check)
                                                .size(px(14.0))
                                                .color(theme.fg_primary),
                                        );
                                    }

                                    let mut item = div()
                                        .id((view.id.clone(), index))
                                        .h(px(FONT_ROW_HEIGHT))
                                        .w_full()
                                        .px(px(10.0))
                                        .rounded(px(8.0))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .cursor_pointer()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(13.0))
                                                .font_weight(if is_selected {
                                                    FontWeight::MEDIUM
                                                } else {
                                                    FontWeight::NORMAL
                                                })
                                                .text_color(theme.fg_primary)
                                                .child(label.clone()),
                                        )
                                        .child(trailing);

                                    if is_highlighted {
                                        item = item.bg(theme.bg_control_hover);
                                    } else if is_selected {
                                        item = item.bg(row_hover_bg);
                                    } else {
                                        item = item.hover(move |s| s.bg(row_hover_bg));
                                    }

                                    if is_open {
                                        item = item
                                            .on_hover(move |&hovered, _window, cx| {
                                                let preview_target =
                                                    FontChoice::from_option(family_hover.clone());

                                                entity_hover.update(cx, |this, cx| {
                                                    if hovered {
                                                        if this.hovered_row == Some(index)
                                                            && this.highlighted_row == Some(index)
                                                        {
                                                            return;
                                                        }

                                                        this.hovered_row = Some(index);
                                                        this.highlighted_row = Some(index);

                                                        this.set_preview(Some(preview_target), cx);

                                                        cx.notify();
                                                    } else if this.hovered_row == Some(index) {
                                                        this.hovered_row = None;

                                                        this.set_preview(None, cx);
                                                    }
                                                });
                                            })
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                move |_event, _window, cx| {
                                                    cx.stop_propagation();

                                                    let chosen = family_click.clone();

                                                    entity_click.update(cx, |this, cx| {
                                                        this.select_option(chosen, cx);
                                                    });
                                                },
                                            );
                                    }

                                    item.into_any_element()
                                }
                            }
                        })
                        .collect()
                })
                .track_scroll(&self.scroll_handle)
                .size_full();

                let mut viewport = div()
                    .id((ElementId::from(self.id.clone()), "font-viewport"))
                    .relative()
                    .w_full()
                    .h(list_height)
                    .child(virtual_list)
                    .child(Scrollbar::vertical(base_scroll));

                if is_open {
                    viewport =
                        viewport.on_hover(cx.listener(|this, &hovered: &bool, _window, cx| {
                            if !hovered && this.hovered_row.is_some() {
                                this.hovered_row = None;

                                this.set_preview(None, cx);
                            }
                        }));
                }

                viewport.into_any_element()
            };

            let mut menu = popover_surface_div(theme)
                .flex()
                .flex_col()
                .w(self.menu_width)
                .p(px(6.0))
                .child(header)
                .child(list_area);

            if is_open {
                menu = menu
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down_out(cx.listener(|this, _event, _window, cx| {
                        this.close(cx);
                    }))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                        match event.keystroke.key.as_str() {
                            "down" => {
                                cx.stop_propagation();

                                this.move_highlight(1, cx);
                            }
                            "up" => {
                                cx.stop_propagation();

                                this.move_highlight(-1, cx);
                            }
                            "escape" => {
                                cx.stop_propagation();

                                this.pending_restore_focus = true;

                                this.close(cx);
                            }
                            _ => {}
                        }
                    }));
            }

            let (corner, pivot) = match self.align {
                SelectAlign::Left => (Anchor::TopLeft, point(0.0, 0.0)),
                SelectAlign::Right => (Anchor::TopRight, point(1.0, 0.0)),
            };

            let animated_menu = overlay_surface_transition(
                (ElementId::from(self.id.clone()), "font-select-sheet"),
                is_open,
                OverlayMotion::popover(pivot, px(-4.0)),
                menu,
            );

            root = root.child(
                div().relative().size_0().child(
                    deferred(
                        anchored()
                            .anchor(corner)
                            .offset(point(px(0.0), px(6.0)))
                            .snap_to_window_with_margin(px(8.0))
                            .child(animated_menu),
                    )
                    .with_priority(self.priority),
                ),
            );
        }

        root
    }
}

fn font_option_matches(selected: &Option<SharedString>, candidate: &Option<SharedString>) -> bool {
    match (selected, candidate) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

fn fallback_entries(preset: FontSelectPreset) -> Vec<SystemFontEntry> {
    preset
        .fallback_families()
        .iter()
        .map(|&name| SystemFontEntry::new(SharedString::new_static(name)))
        .collect()
}

fn recommended_entries(
    catalog: &SystemFontCatalog,
    preset: FontSelectPreset,
) -> Vec<SystemFontEntry> {
    if preset == FontSelectPreset::Prose {
        return catalog.recommended.clone();
    }

    let mut recommended = Vec::new();

    for &candidate in preset.curated_families() {
        let key = candidate.to_lowercase();

        if let Ok(idx) = catalog
            .all
            .binary_search_by(|entry| entry.search_key.as_str().cmp(key.as_str()))
        {
            recommended.push(catalog.all[idx].clone());
        }
    }

    recommended
}

fn build_font_picker_rows(
    catalog: Option<&SystemFontCatalog>,
    loading: bool,
    selected: Option<&SharedString>,
    query: &str,
    preset: FontSelectPreset,
    system_default_label: SharedString,
    cx: &App,
) -> Vec<FontPickerRow> {
    let needle = query.trim().to_lowercase();

    let missing_selected = selected.filter(|current| {
        catalog.is_some_and(|cat| !cat.all.is_empty() && !cat.contains_case_insensitive(current))
    });

    if needle.is_empty() {
        let labels = cx.ui_labels();

        let mut rows = Vec::new();

        rows.push(FontPickerRow::Option {
            family: None,
            label: system_default_label,
            badge: None,
        });

        if let Some(missing) = missing_selected {
            rows.push(FontPickerRow::Option {
                family: Some(missing.clone()),
                label: missing.clone(),
                badge: Some(labels.font_not_installed.clone()),
            });
        }

        let has_installed_all = catalog.is_some_and(|cat| !cat.all.is_empty());

        let recommended = catalog
            .map(|cat| recommended_entries(cat, preset))
            .unwrap_or_default();

        if !recommended.is_empty() {
            rows.push(FontPickerRow::SectionHeader(
                labels.font_group_recommended.clone(),
            ));

            for entry in recommended {
                rows.push(FontPickerRow::Option {
                    family: Some(entry.name.clone()),
                    label: entry.name,
                    badge: None,
                });
            }
        } else if loading || !has_installed_all {
            rows.push(FontPickerRow::SectionHeader(
                labels.font_group_recommended.clone(),
            ));

            for entry in fallback_entries(preset) {
                rows.push(FontPickerRow::Option {
                    label: entry.name.clone(),
                    family: Some(entry.name),
                    badge: None,
                });
            }
        }

        if let Some(cat) = catalog.filter(|cat| !cat.all.is_empty()) {
            rows.push(FontPickerRow::SectionHeader(
                labels.format_font_group_all(cat.all.len()),
            ));

            for entry in &cat.all {
                rows.push(FontPickerRow::Option {
                    family: Some(entry.name.clone()),
                    label: entry.name.clone(),
                    badge: None,
                });
            }
        } else if loading {
            rows.push(FontPickerRow::LoadingIndicator);
        }

        return rows;
    }

    let labels = cx.ui_labels();

    let mut rows = Vec::new();

    if system_default_label.to_lowercase().contains(&needle) || "system default".contains(&needle) {
        rows.push(FontPickerRow::Option {
            family: None,
            label: system_default_label,
            badge: None,
        });
    }

    if let Some(missing) = missing_selected
        && missing.to_lowercase().contains(&needle)
    {
        rows.push(FontPickerRow::Option {
            family: Some(missing.clone()),
            label: missing.clone(),
            badge: Some(labels.font_not_installed.clone()),
        });
    }

    let fallback;

    let pool: &[SystemFontEntry] = match catalog {
        Some(cat) if !cat.all.is_empty() => &cat.all,
        _ => {
            fallback = fallback_entries(preset);

            &fallback
        }
    };

    let mut prefix_matches = Vec::new();
    let mut substring_matches = Vec::new();

    for entry in pool {
        if entry.search_key.starts_with(&needle) {
            prefix_matches.push(entry);
        } else if entry.search_key.contains(&needle) {
            substring_matches.push(entry);
        }
    }

    for entry in prefix_matches.into_iter().chain(substring_matches) {
        rows.push(FontPickerRow::Option {
            family: Some(entry.name.clone()),
            label: entry.name.clone(),
            badge: None,
        });
    }

    if loading && catalog.is_none() {
        rows.push(FontPickerRow::LoadingIndicator);
    }

    rows
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{TestAppContext, WindowAppearance};

    use super::*;

    #[test]
    fn catalog_filters_hidden_deduplicates_sorts_and_intersects_recommended() {
        let raw = vec![
            ".AppleSystemUIFont".to_string(),
            ".SF NS".to_string(),
            "   ".to_string(),
            "menlo".to_string(),
            "Zapfino".to_string(),
            "PingFang SC".to_string(),
            "PingFang SC".to_string(),
            "Arial".to_string(),
            "Georgia".to_string(),
            "helvetica neue".to_string(),
        ];

        let catalog = SystemFontCatalog::from_font_names(raw);

        let all_names: Vec<&str> = catalog.all.iter().map(|e| e.name.as_ref()).collect();

        assert_eq!(
            all_names,
            vec![
                "Arial",
                "Georgia",
                "helvetica neue",
                "menlo",
                "PingFang SC",
                "Zapfino",
            ]
        );

        let recommended_names: Vec<&str> = catalog
            .recommended
            .iter()
            .map(|e| e.name.as_ref())
            .collect();

        assert_eq!(
            recommended_names,
            vec!["PingFang SC", "helvetica neue", "Georgia", "menlo"]
        );

        assert!(catalog.contains_case_insensitive("PINGFANG SC"));
        assert!(!catalog.contains_case_insensitive("Comic Sans MS"));
    }

    #[gpui::test]
    async fn font_select_async_load_search_ranking_keyboard_and_preview(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::init(cx, WindowAppearance::Light);
        });

        cx.update(|cx| {
            ensure_system_fonts_loaded(cx, false);
        });

        cx.run_until_parked();

        cx.update(|cx| {
            let (catalog, loading) = system_font_catalog_snapshot(cx);

            assert!(!loading, "background font scan should finish cleanly");
            assert!(
                catalog.is_some(),
                "background scan should publish a catalog snapshot"
            );
        });

        cx.update(|cx| {
            set_system_font_catalog(
                vec![
                    ".AppleSystemUIFont".to_string(),
                    "JetBrains Mono".to_string(),
                    "MyJetSans".to_string(),
                    "PingFang SC".to_string(),
                    "Georgia".to_string(),
                    "Menlo".to_string(),
                ],
                cx,
            );
        });

        let selected_events: Rc<RefCell<Vec<Option<SharedString>>>> = Rc::new(RefCell::new(vec![]));

        let preview_events: Rc<RefCell<Vec<Option<FontChoice>>>> = Rc::new(RefCell::new(vec![]));

        let (picker, visual_cx) = cx.add_window_view(|_window, cx| {
            FontSelect::new(
                "test-font-picker",
                Some(SharedString::new_static("MissingFont")),
                cx,
            )
        });

        let selected_sink = Rc::clone(&selected_events);
        let preview_sink = Rc::clone(&preview_events);

        let _sub = visual_cx.update(|_window, cx| {
            cx.subscribe(
                &picker,
                move |_entity, event: &FontSelectEvent, _cx| match event {
                    FontSelectEvent::Select(choice) => {
                        selected_sink.borrow_mut().push(choice.clone());
                    }
                    FontSelectEvent::PreviewChanged(preview) => {
                        preview_sink.borrow_mut().push(preview.clone());
                    }
                    FontSelectEvent::OpenChanged(_) => {}
                },
            )
        });

        picker.update_in(visual_cx, |picker, window, cx| {
            picker.open(window, cx);
        });

        visual_cx.run_until_parked();

        let browse_options = picker.read_with(visual_cx, |picker, _| {
            picker.visible_option_names_for_test()
        });

        assert_eq!(browse_options[0], None);
        assert_eq!(browse_options[1].as_deref(), Some("MissingFont"));
        assert!(
            !browse_options
                .iter()
                .any(|item| item.as_deref() == Some(".AppleSystemUIFont")),
            "hidden dot-prefixed fonts should never appear"
        );

        // Search puts prefix matches ("JetBrains Mono") ahead of substring matches ("MyJetSans").
        picker.update(visual_cx, |picker, cx| {
            picker.set_search_query_for_test("jet", cx);
        });

        visual_cx.run_until_parked();

        let filtered = picker.read_with(visual_cx, |picker, _| {
            picker.visible_option_names_for_test()
        });

        assert_eq!(
            filtered,
            vec![
                Some("JetBrains Mono".to_string()),
                Some("MyJetSans".to_string()),
            ]
        );

        // Arrow down moves highlight to MyJetSans and emits live preview.
        visual_cx.simulate_keystrokes("down");
        visual_cx.run_until_parked();

        assert_eq!(
            preview_events.borrow().last().cloned(),
            Some(Some(FontChoice::Family(SharedString::new_static(
                "MyJetSans"
            ))))
        );

        // Enter commits highlighted font, closes dropdown, and resets live preview.
        visual_cx.simulate_keystrokes("enter");
        visual_cx.run_until_parked();

        assert_eq!(
            selected_events.borrow().last().cloned(),
            Some(Some(SharedString::new_static("MyJetSans")))
        );
        assert!(
            !picker.read_with(visual_cx, |picker, _| picker.is_open()),
            "committing selection should close dropdown"
        );
        assert_eq!(
            preview_events.borrow().last().cloned(),
            Some(None),
            "closing dropdown should clear live preview"
        );

        // Reopen and press Escape: closes dropdown cleanly without committing.
        picker.update_in(visual_cx, |picker, window, cx| {
            picker.open(window, cx);
        });

        visual_cx.run_until_parked();

        assert!(picker.read_with(visual_cx, |picker, _| picker.is_open()));

        visual_cx.simulate_keystrokes("escape");
        visual_cx.run_until_parked();

        assert!(!picker.read_with(visual_cx, |picker, _| picker.is_open()));
    }

    #[gpui::test]
    fn ui_and_mono_presets_recommend_matching_families(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::init(cx, WindowAppearance::Light);

            set_system_font_catalog(
                vec![
                    "Segoe UI Variable Text".to_string(),
                    "Cascadia Mono".to_string(),
                    "Consolas".to_string(),
                    "Georgia".to_string(),
                ],
                cx,
            );
        });

        let (mono_picker, visual_cx) = cx.add_window_view(|_window, cx| {
            FontSelect::new("test-mono-font-select", None, cx)
                .preset(FontSelectPreset::Monospace)
                .default_font_name("Cascadia Mono")
        });

        mono_picker.update_in(visual_cx, |picker, window, cx| {
            picker.open(window, cx);
        });

        visual_cx.run_until_parked();

        let mono_rows = mono_picker.read_with(visual_cx, |picker, _| {
            picker.visible_option_names_for_test()
        });

        assert_eq!(mono_rows[0], None);
        assert_eq!(mono_rows[1].as_deref(), Some("Cascadia Mono"));
        assert_eq!(mono_rows[2].as_deref(), Some("Consolas"));
    }
}
