use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext, Context, ElementId, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Global, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement,
    Pixels, Render, ScrollStrategy, SharedString, StatefulInteractiveElement, Styled, Subscription,
    Task, UniformListScrollHandle, Window, div, px, uniform_list,
};

use crate::assets::IconName;
use crate::button::IconButton;
use crate::icon::Spinner;
use crate::labels::{ActiveUiLabels, UiLabels};
use crate::overlay_host::{
    MenuNavAction, OVERLAY_PRIORITY_SELECT, TransientOverlayKind, aligned_dropdown_root,
    anchored_overlay, dropdown_placement, dropdown_trigger_pill, edge_selectable_index,
    menu_option_row, menu_pill_badge, menu_section_header, menu_trailing_with_check,
    parse_menu_nav_key, register_entity_overlay, step_selectable_index, transient_popover_surface,
    unregister_transient_overlay,
};
use crate::overlay_transition::{AnimatedPresence, OverlayMotion};
use crate::scrollbar::Scrollbar;
use crate::select::SelectAlign;
use crate::styled_ext::{Disableable, StyledExt, UiSize, h_flex, h_stack};
use crate::text_buffer::TextInputEvent;
use crate::text_input::TextInputView;
use crate::theme::{ActiveTheme, Theme};
use crate::tooltip::tooltip_text;

const FONT_ROW_HEIGHT: f32 = 32.0;
const MAX_VISIBLE_ROWS: usize = 8;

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

/// Controls which curated recommendations appear in a [`FontSelect`] dropdown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FontSelectPreset {
    #[default]
    Prose,
    Ui,
    Monospace,
}

impl FontSelectPreset {
    const fn csvs(self) -> (&'static str, &'static str) {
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

fn intersect_curated(all: &[SystemFontEntry], curated_csv: &str) -> Vec<SystemFontEntry> {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontChoice {
    SystemDefault,
    Family(SharedString),
}

impl FontChoice {
    pub fn from_option(family: Option<SharedString>) -> Self {
        family.map_or(Self::SystemDefault, Self::Family)
    }

    pub fn into_option(self) -> Option<SharedString> {
        match self {
            Self::SystemDefault => None,
            Self::Family(family) => Some(family),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FontSelectEvent {
    Select(Option<SharedString>),
    PreviewChanged(Option<FontChoice>),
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
    fn family_opt(name: SharedString) -> Self {
        Self::Option {
            family: Some(name.clone()),
            label: name,
            badge: None,
        }
    }

    fn choice(&self) -> Option<FontChoice> {
        match self {
            Self::Option { family, .. } => Some(FontChoice::from_option(family.clone())),
            _ => None,
        }
    }

    fn is_selectable(&self) -> bool {
        matches!(self, Self::Option { .. })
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
        let _ = cx.default_global::<SystemFontCatalogStore>();

        let search_input = cx.new(|cx| {
            TextInputView::new(cx)
                .search()
                .placeholder(cx.ui_labels().font_search_placeholder.clone())
        });
        let input_locale = search_input.clone();

        let _subscriptions = vec![
            cx.subscribe(&search_input, |this, _, ev: &TextInputEvent, cx| match ev {
                TextInputEvent::Changed(v) => this.apply_query(v.to_string(), false, true, cx),
                TextInputEvent::Submit(_) => this.commit_highlighted(cx),
                TextInputEvent::Escape => this.dismiss_with_focus(cx),
            }),
            cx.observe_global::<SystemFontCatalogStore>(|this, cx| {
                if !this.open_presence.is_mounted() {
                    return;
                }

                this.rebuild_rows(cx);

                if !this.is_selectable(this.highlighted_row) {
                    this.highlighted_row = this.preferred_row();
                }

                cx.notify();
            }),
            cx.observe_global::<Theme>(|_, cx| cx.notify()),
            cx.observe_global::<UiLabels>(move |this, cx| {
                let ph = cx.ui_labels().font_search_placeholder.clone();
                input_locale.update(cx, |input, cx| input.set_placeholder(ph, cx));

                if this.open_presence.is_mounted() {
                    this.rebuild_rows(cx);
                }

                cx.notify();
            }),
        ];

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
            _subscriptions,
        }
    }

    define_setters!(@val
        align(SelectAlign) => align;
        preset(FontSelectPreset) => preset;
        min_width(Pixels) => min_width;
        menu_width(Pixels) => menu_width;
        priority(usize) => priority;
    );

    pub fn default_font_name(mut self, name: impl Into<SharedString>) -> Self {
        self.default_font_name = Some(name.into());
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
        self.set_query_input(String::new(), true, cx);
        self.pending_restore_focus = false;
        self.open_presence.open((), cx);

        register_entity_overlay(
            TransientOverlayKind::FontSelect,
            self.id.clone(),
            &cx.entity(),
            Self::is_open,
            Self::close,
            cx,
        );

        self.rebuild_rows(cx);
        self.focus_row(self.preferred_row(), ScrollStrategy::Center, false, cx);
        let input_focus = self.search_input.read(cx).focus_handle(cx);
        window.focus(&input_focus, cx);
        cx.emit(FontSelectEvent::OpenChanged(true));
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        self.close_inner(false, cx);
    }

    pub fn close_immediately(&mut self, cx: &mut Context<Self>) {
        self.close_inner(true, cx);
    }

    fn dismiss_with_focus(&mut self, cx: &mut Context<Self>) {
        self.pending_restore_focus = true;
        self.close(cx);
    }

    fn close_inner(&mut self, immediate: bool, cx: &mut Context<Self>) {
        let was_open = self.open_presence.is_open();
        self.hovered_row = None;
        self.set_preview(None, cx);

        if !was_open && !immediate {
            return;
        }

        self.set_query_input(String::new(), true, cx);
        unregister_transient_overlay(cx.entity_id(), cx);

        if immediate {
            self.rows.clear();
            self.open_presence.close_immediately(cx);
        } else {
            self.open_presence.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |this| &mut this.open_presence,
                cx,
            );
        }

        if was_open {
            cx.emit(FontSelectEvent::OpenChanged(false));
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_search_query_for_test(&mut self, query: impl Into<String>, cx: &mut Context<Self>) {
        self.apply_query(query.into(), true, false, cx);
    }

    fn set_query_input(&mut self, query: String, sync: bool, cx: &mut Context<Self>) {
        self.query = query;
        self.hovered_row = None;

        if sync {
            let text = self.query.clone();
            self.search_input
                .update(cx, |input, cx| input.set_value(&text, cx));
        }
    }

    fn apply_query(&mut self, query: String, sync: bool, preview: bool, cx: &mut Context<Self>) {
        self.set_query_input(query, sync, cx);
        self.rebuild_rows(cx);
        let first = self.edge_row(false);
        self.focus_row(first, ScrollStrategy::Top, preview, cx);
        cx.notify();
    }

    fn focus_row(
        &mut self,
        idx: Option<usize>,
        strategy: ScrollStrategy,
        preview: bool,
        cx: &mut Context<Self>,
    ) {
        self.highlighted_row = idx;

        if let Some(i) = idx {
            self.hovered_row = None;
            self.scroll_handle.scroll_to_item(i, strategy);
        }

        if preview {
            let choice = idx
                .and_then(|i| self.rows.get(i))
                .and_then(FontPickerRow::choice);
            self.set_preview(choice, cx);
        }
    }

    fn on_row_hover(
        &mut self,
        index: usize,
        family: Option<SharedString>,
        hovered: bool,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            if self.hovered_row == Some(index) && self.highlighted_row == Some(index) {
                return;
            }

            self.hovered_row = Some(index);
            self.highlighted_row = Some(index);
            self.set_preview(Some(FontChoice::from_option(family)), cx);
            cx.notify();
        } else if self.hovered_row == Some(index) {
            self.hovered_row = None;
            self.set_preview(None, cx);
        }
    }

    fn set_preview(&mut self, next: Option<FontChoice>, cx: &mut Context<Self>) {
        if self.preview_font != next {
            self.preview_font = next.clone();
            cx.emit(FontSelectEvent::PreviewChanged(next));
        }
    }

    fn select_option(&mut self, family: Option<SharedString>, cx: &mut Context<Self>) {
        self.selected = family.clone();
        cx.emit(FontSelectEvent::Select(family));
        self.dismiss_with_focus(cx);
    }

    fn commit_highlighted(&mut self, cx: &mut Context<Self>) {
        let idx = self
            .highlighted_row
            .filter(|&i| self.is_selectable(Some(i)))
            .or_else(|| self.edge_row(false));

        if let Some(choice) = idx
            .and_then(|i| self.rows.get(i))
            .and_then(FontPickerRow::choice)
        {
            self.select_option(choice.into_option(), cx);
        }
    }

    fn handle_nav_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(action) = parse_menu_nav_key(event) else {
            return;
        };

        let next = match action {
            MenuNavAction::Move(delta) => {
                cx.stop_propagation();
                step_selectable_index(self.rows.len(), self.highlighted_row, delta, |i| {
                    self.rows[i].is_selectable()
                })
            }
            MenuNavAction::First | MenuNavAction::Last if self.query.is_empty() => {
                cx.stop_propagation();
                self.edge_row(action == MenuNavAction::Last)
            }
            MenuNavAction::Dismiss => {
                cx.stop_propagation();
                self.dismiss_with_focus(cx);
                return;
            }
            _ => return,
        };

        self.focus_row(next, ScrollStrategy::Nearest, next.is_some(), cx);

        if next.is_some() {
            cx.notify();
        }
    }

    fn is_selectable(&self, idx: Option<usize>) -> bool {
        idx.and_then(|i| self.rows.get(i))
            .is_some_and(FontPickerRow::is_selectable)
    }

    fn edge_row(&self, from_end: bool) -> Option<usize> {
        edge_selectable_index(self.rows.len(), from_end, |i| self.rows[i].is_selectable())
    }

    fn preferred_row(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| {
                matches!(row, FontPickerRow::Option { family, .. } if font_option_matches(&self.selected, family))
            })
            .or_else(|| self.edge_row(false))
    }

    fn rebuild_rows(&mut self, cx: &App) {
        let (catalog, loading) = system_font_catalog_snapshot(cx);

        self.rows = build_font_picker_rows(
            catalog.as_deref(),
            loading,
            self.selected.as_ref(),
            &self.query,
            self.preset,
            self.default_option_label(cx),
            cx,
        );
    }

    fn default_option_label(&self, cx: &App) -> SharedString {
        let labels = cx.ui_labels();

        self.default_font_name.as_ref().map_or_else(
            || labels.font_system_default.clone(),
            |name| labels.format_font_default_with_name(name.as_ref()),
        )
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
        let (is_open, is_mounted) = (
            self.open_presence.is_open(),
            self.open_presence.is_mounted(),
        );
        let (_, loading) = system_font_catalog_snapshot(cx);
        let label = self
            .selected
            .clone()
            .unwrap_or_else(|| self.default_option_label(cx));
        let open_entity = cx.entity();

        let trigger = dropdown_trigger_pill(
            self.id.clone(),
            is_open,
            self.disabled,
            false,
            false,
            self.min_width,
            Some(px(240.0)),
            div().ellipsis().child(label).into_any_element(),
            Some(Rc::new(move |w, cx| {
                open_entity.update(cx, |this, cx| this.open(w, cx))
            })),
            theme,
        );

        let mut root = aligned_dropdown_root(self.align)
            .track_focus(&self.focus_handle)
            .child(trigger);

        if !is_mounted || self.disabled {
            return root;
        }

        let refresh_slot = if loading {
            h_flex()
                .size(px(26.0))
                .justify_center()
                .flex_shrink_0()
                .child(Spinner::new().size(px(13.0)))
                .into_any_element()
        } else {
            IconButton::new(
                (ElementId::from(self.id.clone()), "refresh"),
                IconName::RefreshCw,
            )
            .size(UiSize::Xs)
            .ghost()
            .tooltip(tooltip_text(cx.ui_labels().font_refresh.clone()))
            .on_click(|_, _, cx| ensure_system_fonts_loaded(cx, true))
            .into_any_element()
        };

        let header = h_stack(6.0)
            .px(px(2.0))
            .pb(px(6.0))
            .child(div().flex_1().min_w_0().child(self.search_input.clone()))
            .child(refresh_slot);

        let row_count = self.rows.len();

        let list_area = if row_count == 0 {
            h_flex()
                .w_full()
                .h(px(88.0))
                .justify_center()
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .child(cx.ui_labels().font_no_results.clone())
                .into_any_element()
        } else {
            let list_h = px((row_count.min(MAX_VISIBLE_ROWS) as f32) * FONT_ROW_HEIGHT)
                .max(px(FONT_ROW_HEIGHT * 2.0));
            let entity = cx.entity();
            let base_scroll = self.scroll_handle.0.borrow().base_handle.clone();

            let list = uniform_list(
                (ElementId::from(self.id.clone()), "font-list"),
                row_count,
                move |range, _, cx| {
                    range
                        .map(|i| render_font_row(&entity, i, is_open, cx))
                        .collect()
                },
            )
            .track_scroll(&self.scroll_handle)
            .size_full();

            div()
                .id((ElementId::from(self.id.clone()), "font-viewport"))
                .relative()
                .w_full()
                .h(list_h)
                .child(list)
                .child(Scrollbar::vertical(base_scroll))
                .when(is_open, |vp| {
                    vp.on_hover(cx.listener(|this, &hovered: &bool, _, cx| {
                        if !hovered && this.hovered_row.is_some() {
                            this.hovered_row = None;
                            this.set_preview(None, cx);
                        }
                    }))
                })
                .into_any_element()
        };

        let dismiss_entity = cx.entity();

        let menu = transient_popover_surface(
            theme,
            is_open,
            false,
            Some(Rc::new(move |_, cx| {
                dismiss_entity.update(cx, |this, cx| this.close(cx))
            })),
        )
        .flex()
        .flex_col()
        .w(self.menu_width)
        .p(px(6.0))
        .child(header)
        .child(list_area)
        .when(is_open, |m| {
            m.on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| this.handle_nav_key(ev, cx)))
        });

        root = root.child(anchored_overlay(
            (ElementId::from(self.id.clone()), "font-select-sheet"),
            dropdown_placement(self.align, false),
            is_open,
            self.priority,
            px(8.0),
            menu,
        ));

        root
    }
}

fn render_font_row(
    entity: &Entity<FontSelect>,
    index: usize,
    is_open: bool,
    cx: &App,
) -> AnyElement {
    let view = entity.read(cx);
    let theme = cx.theme();

    let Some(row) = view.rows.get(index) else {
        return div().h(px(FONT_ROW_HEIGHT)).into_any_element();
    };

    match row {
        FontPickerRow::SectionHeader(title) => menu_section_header(title.clone(), theme)
            .h(px(FONT_ROW_HEIGHT))
            .w_full()
            .pb(px(4.0))
            .flex()
            .items_end()
            .into_any_element(),
        FontPickerRow::LoadingIndicator => h_stack(8.0)
            .h(px(FONT_ROW_HEIGHT))
            .w_full()
            .px(px(10.0))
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

            let badge_el = badge.as_ref().map(|b| {
                menu_pill_badge(b.clone(), theme.bg_control_hover, px(10.0), px(1.0), theme)
                    .into_any_element()
            });
            let trailing =
                menu_trailing_with_check(6.0, badge_el, is_selected.then_some(theme.fg_primary));
            let bg = is_highlighted
                .then_some(theme.bg_control_hover)
                .or_else(|| is_selected.then_some(theme.bg_control));

            let weight = if is_selected {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            };

            menu_option_row(
                (view.id.clone(), index),
                px(8.0),
                div()
                    .ellipsis()
                    .text_size(px(13.0))
                    .font_weight(weight)
                    .text_color(theme.fg_primary)
                    .child(label.clone()),
                Some(trailing),
                bg,
                Some(theme.bg_control),
            )
            .h(px(FONT_ROW_HEIGHT))
            .cursor_pointer()
            .when(is_open, |item| {
                let (fam_h, fam_c, ent_h, ent_c) = (
                    family.clone(),
                    family.clone(),
                    entity.clone(),
                    entity.clone(),
                );

                item.on_hover(move |&hovered, _, cx| {
                    let fam = fam_h.clone();
                    ent_h.update(cx, |this, cx| this.on_row_hover(index, fam, hovered, cx));
                })
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    let chosen = fam_c.clone();
                    ent_c.update(cx, |this, cx| this.select_option(chosen, cx));
                })
            })
            .into_any_element()
        }
    }
}

fn font_option_matches(selected: &Option<SharedString>, candidate: &Option<SharedString>) -> bool {
    match (selected, candidate) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

fn fallback_entries(csv: &'static str) -> Vec<SystemFontEntry> {
    csv.split(',')
        .map(|n| SystemFontEntry::new(SharedString::new_static(n)))
        .collect()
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
    let labels = cx.ui_labels();
    let needle = query.trim().to_lowercase();
    let (curated_csv, fallback_csv) = preset.csvs();
    let installed = catalog.filter(|cat| !cat.all.is_empty());
    let mut rows = Vec::new();

    if needle.is_empty()
        || system_default_label.to_lowercase().contains(&needle)
        || "system default".contains(&needle)
    {
        rows.push(FontPickerRow::Option {
            family: None,
            label: system_default_label,
            badge: None,
        });
    }

    if let Some(cur) = selected
        && installed.is_some_and(|cat| !cat.contains_case_insensitive(cur))
        && (needle.is_empty() || cur.to_lowercase().contains(&needle))
    {
        rows.push(FontPickerRow::Option {
            family: Some(cur.clone()),
            label: cur.clone(),
            badge: Some(labels.font_not_installed.clone()),
        });
    }

    let push_section =
        |rows: &mut Vec<FontPickerRow>, title: SharedString, names: &[SystemFontEntry]| {
            rows.push(FontPickerRow::SectionHeader(title));
            rows.extend(
                names
                    .iter()
                    .map(|e| FontPickerRow::family_opt(e.name.clone())),
            );
        };

    if needle.is_empty() {
        let rec = match catalog {
            Some(cat) if preset == FontSelectPreset::Prose => cat.recommended.clone(),
            Some(cat) => intersect_curated(&cat.all, curated_csv),
            None => Vec::new(),
        };

        let section = if !rec.is_empty() {
            Some(rec)
        } else if loading || installed.is_none() {
            Some(fallback_entries(fallback_csv))
        } else {
            None
        };

        if let Some(entries) = section {
            push_section(&mut rows, labels.font_group_recommended.clone(), &entries);
        }

        if let Some(cat) = installed {
            push_section(
                &mut rows,
                labels.format_font_group_all(cat.all.len()),
                &cat.all,
            );
        } else if loading {
            rows.push(FontPickerRow::LoadingIndicator);
        }

        return rows;
    }

    let fallback;

    let pool: &[SystemFontEntry] = match installed {
        Some(cat) => &cat.all,
        None => {
            fallback = fallback_entries(fallback_csv);
            &fallback
        }
    };

    let (mut prefix, mut sub) = (Vec::new(), Vec::new());

    for entry in pool {
        if entry.search_key.starts_with(&needle) {
            prefix.push(entry);
        } else if entry.search_key.contains(&needle) {
            sub.push(entry);
        }
    }

    rows.extend(
        prefix
            .into_iter()
            .chain(sub)
            .map(|e| FontPickerRow::family_opt(e.name.clone())),
    );

    if loading && catalog.is_none() {
        rows.push(FontPickerRow::LoadingIndicator);
    }

    rows
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{Modifiers, TestAppContext, WindowAppearance};

    use super::*;
    use crate::select::{Select, SelectOption, dismiss_active_select, is_select_open};

    fn names(csv: &str) -> Vec<String> {
        csv.split(',').map(str::to_string).collect()
    }

    fn option_names(picker: &FontSelect) -> Vec<Option<String>> {
        picker
            .rows
            .iter()
            .filter_map(|r| match r {
                FontPickerRow::Option { family, .. } => {
                    Some(family.as_ref().map(ToString::to_string))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn catalog_filters_hidden_deduplicates_sorts_and_intersects_recommended() {
        let cat = SystemFontCatalog::from_font_names(names(
            ".AppleSystemUIFont,.SF NS,   ,menlo,Zapfino,PingFang SC,PingFang SC,Arial,Georgia,helvetica neue",
        ));
        let all: Vec<&str> = cat.all.iter().map(|e| e.name.as_ref()).collect();
        let rec: Vec<&str> = cat.recommended.iter().map(|e| e.name.as_ref()).collect();
        assert_eq!(
            all,
            names("Arial,Georgia,helvetica neue,menlo,PingFang SC,Zapfino")
        );
        assert_eq!(rec, names("PingFang SC,helvetica neue,Georgia,menlo"));
        assert!(cat.contains_case_insensitive("PINGFANG SC"));
        assert!(!cat.contains_case_insensitive("Comic Sans MS"));
    }

    #[gpui::test]
    async fn font_select_async_load_search_ranking_keyboard_and_preview(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::init(cx, WindowAppearance::Light);
            ensure_system_fonts_loaded(cx, false);
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let (catalog, loading) = system_font_catalog_snapshot(cx);
            assert!(!loading && catalog.is_some());
            set_system_font_catalog(
                names(".AppleSystemUIFont,JetBrains Mono,MyJetSans,PingFang SC,Georgia,Menlo"),
                cx,
            );
        });

        let selected: Rc<RefCell<Vec<Option<SharedString>>>> = Rc::new(RefCell::new(vec![]));
        let previews: Rc<RefCell<Vec<Option<FontChoice>>>> = Rc::new(RefCell::new(vec![]));
        let (picker, vcx) = cx.add_window_view(|_, cx| {
            FontSelect::new("test-font-picker", Some("MissingFont".into()), cx)
        });
        let (sel_sink, prev_sink) = (Rc::clone(&selected), Rc::clone(&previews));

        let _sub = vcx.update(|_, cx| {
            cx.subscribe(&picker, move |_, ev: &FontSelectEvent, _| match ev {
                FontSelectEvent::Select(c) => sel_sink.borrow_mut().push(c.clone()),
                FontSelectEvent::PreviewChanged(p) => prev_sink.borrow_mut().push(p.clone()),
                FontSelectEvent::OpenChanged(_) => {}
            })
        });

        picker.update_in(vcx, |p, w, cx| p.open(w, cx));
        vcx.run_until_parked();
        let browse = picker.read_with(vcx, |p, _| option_names(p));
        let top = (browse[0].as_deref(), browse[1].as_deref());
        assert_eq!(top, (None, Some("MissingFont")));
        assert!(
            !browse
                .iter()
                .any(|x| x.as_deref() == Some(".AppleSystemUIFont"))
        );

        picker.update(vcx, |p, cx| p.set_search_query_for_test("jet", cx));
        vcx.run_until_parked();
        let filtered = picker.read_with(vcx, |p, _| option_names(p));
        assert_eq!(
            filtered,
            vec![Some("JetBrains Mono".into()), Some("MyJetSans".into())]
        );

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        let want_preview = Some(FontChoice::Family("MyJetSans".into()));
        assert_eq!(previews.borrow().last(), Some(&want_preview));

        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert_eq!(selected.borrow().last(), Some(&Some("MyJetSans".into())));
        assert!(!picker.read_with(vcx, |p, _| p.is_open()));
        assert_eq!(previews.borrow().last(), Some(&None));

        picker.update_in(vcx, |p, w, cx| p.open(w, cx));
        vcx.run_until_parked();
        assert!(picker.read_with(vcx, |p, _| p.is_open()));
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(!picker.read_with(vcx, |p, _| p.is_open()));
    }

    #[gpui::test]
    fn ui_and_mono_presets_recommend_matching_families(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::init(cx, WindowAppearance::Light);
            set_system_font_catalog(
                names("Segoe UI Variable Text,Cascadia Mono,Consolas,Georgia"),
                cx,
            );
        });

        let (mono, vcx) = cx.add_window_view(|_, cx| {
            FontSelect::new("test-mono-font-select", None, cx)
                .preset(FontSelectPreset::Monospace)
                .default_font_name("Cascadia Mono")
        });

        mono.update_in(vcx, |p, w, cx| p.open(w, cx));
        vcx.run_until_parked();
        let rows = mono.read_with(vcx, |p, _| option_names(p));
        let top = (rows[0].as_deref(), rows[1].as_deref(), rows[2].as_deref());
        assert_eq!(top, (None, Some("Cascadia Mono"), Some("Consolas")));
    }

    #[gpui::test]
    fn font_select_coordinates_with_sibling_select_and_font_select_overlays(
        cx: &mut TestAppContext,
    ) {
        struct Harness {
            a: Entity<FontSelect>,
            b: Entity<FontSelect>,
        }

        impl Render for Harness {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let opts = vec![SelectOption::new("One"), SelectOption::new("Two")];

                div()
                    .flex()
                    .gap(px(16.0))
                    .p(px(16.0))
                    .size_full()
                    .child(Select::auto("coord-select", opts, 0).align(SelectAlign::Left))
                    .child(self.a.clone())
                    .child(self.b.clone())
            }
        }

        cx.update(|cx| {
            crate::init(cx, WindowAppearance::Light);
            set_system_font_catalog(names("Inter,Menlo"), cx);
        });

        let (view, vcx) = cx.add_window_view(|_, cx| Harness {
            a: cx.new(|cx| FontSelect::new("coord-font-a", None, cx).align(SelectAlign::Left)),
            b: cx.new(|cx| FontSelect::new("coord-font-b", None, cx).align(SelectAlign::Left)),
        });
        vcx.run_until_parked();
        let (a, b) = view.read_with(vcx, |v, _| (v.a.clone(), v.b.clone()));
        let pt = vcx.debug_bounds("coord-select").expect("select").center();

        vcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert!(vcx.read(|cx| is_select_open("coord-select", cx)));

        a.update_in(vcx, |p, w, cx| p.open(w, cx));
        vcx.run_until_parked();
        assert!(!vcx.read(|cx| is_select_open("coord-select", cx)));
        assert!(a.read_with(vcx, |p, _| p.is_open()));
        assert!(!vcx.update(|_, cx| dismiss_active_select(cx)));
        assert!(a.read_with(vcx, |p, _| p.is_open()));

        b.update_in(vcx, |p, w, cx| p.open(w, cx));
        vcx.run_until_parked();
        assert!(!a.read_with(vcx, |p, _| p.is_open()));
        assert!(b.read_with(vcx, |p, _| p.is_open()));

        vcx.simulate_mouse_down(pt, MouseButton::Left, Modifiers::none());
        vcx.run_until_parked();
        assert!(!b.read_with(vcx, |p, _| p.is_open()));
        assert!(vcx.read(|cx| is_select_open("coord-select", cx)));
    }
}
