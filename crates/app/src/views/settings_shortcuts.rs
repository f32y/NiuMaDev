//! Keyboard shortcuts settings panel styled as a dense VSCode-inspired sortable table
//! within NiuMaDev's hairline card design system: fixed send-key bar and search/filter
//! toolbar, zebra-striped single-line rows, inline chord recording, keyboard navigation,
//! hover row actions, and a row context menu.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, ClipboardItem, Context, Entity, FocusHandle,
    Focusable, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, Keystroke, MouseButton,
    MouseDownEvent, OperatingSystem, ParentElement, Pixels, Point, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_i18n::{ActiveLocale, ResolvedLocale, tr, translate_in_app};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, Badge, Banner, Button, ContextMenu, ContextMenuItem,
    Disableable, EmptyState, Icon, IconButton, IconName, IndexedFilterCache, KbdChord,
    MenuNavAction, OverlayMotion, ScrollArea, SegmentedControl, StatusDot, StyledExt,
    TextInputEvent, TextInputView, UiSize, UiTone, edge_selectable_index, h_between_gap, h_stack,
    parse_menu_nav_key, shrink0_text, step_selectable_index, text_el, tokens_match_any,
    tooltip_text, trunc_text, v_flex, v_stack,
};

use crate::app_state::AppState;
use crate::shortcuts::{
    ACTION_APP_HIDE, ACTION_APP_HIDE_OTHERS, SHORTCUT_SPECS, find_shortcut_conflicts,
    format_shortcut_for_os, format_shortcut_tokens_for_os, keystroke_to_shortcut_spec,
    resolve_shortcut_for_os, set_global_shortcuts_paused,
};
use crate::views::ShellOverlayState;
use crate::views::settings_dialog::SettingsSection;
use crate::views::settings_helpers::{
    PrefsBinder, SETTINGS_SELECT_PRIORITY, observe_section_revisions_with_locale,
    send_shortcut_control,
};

const ROW_HEIGHT_PX: f32 = 32.0;
const KEYBINDING_COL_WIDTH_PX: f32 = 184.0;
const SOURCE_COL_WIDTH_PX: f32 = 96.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ShortcutFilter {
    #[default]
    All,
    Modified,
    Conflicts,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SortColumn {
    #[default]
    Default,
    Command,
    Keybinding,
    Source,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SortDirection {
    #[default]
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureMode {
    BindAction(&'static str),
    SearchByKeys,
}

#[derive(Clone, Debug)]
struct ShortcutContextMenu {
    action_id: &'static str,
    position: Point<Pixels>,
}

struct PreparedShortcutRow {
    spec_index: usize,
    row_group: SharedString,
    action_id: &'static str,
    action_id_lower: String,
    category_prefix: SharedString,
    category_label_lower: String,
    label: SharedString,
    label_lower: String,
    context_chip: Option<SharedString>,
    context_lower: Option<String>,
    has_binding: bool,
    formatted: Option<SharedString>,
    formatted_lower: Option<String>,
    key_tokens: Option<Rc<[Vec<SharedString>]>>,
    is_modified: bool,
    conflict_badge: Option<SharedString>,
    command_tooltip: SharedString,
}

type ShortcutsFilterKey = (
    u64,
    ResolvedLocale,
    OperatingSystem,
    ShortcutFilter,
    SortColumn,
    SortDirection,
);

struct PreparedShortcutsCache {
    settings_revision: u64,
    locale: ResolvedLocale,
    os: OperatingSystem,
    modified_count: usize,
    conflict_count: usize,
    rows: Vec<PreparedShortcutRow>,
}

fn filter_and_sort_shortcut_rows(
    rows: &[PreparedShortcutRow],
    filter: ShortcutFilter,
    sort_column: SortColumn,
    sort_direction: SortDirection,
    tokens: &[String],
) -> Vec<usize> {
    let mut indices: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| match filter {
            ShortcutFilter::All => true,
            ShortcutFilter::Modified => row.is_modified,
            ShortcutFilter::Conflicts => row.conflict_badge.is_some(),
        })
        .filter(|(_, row)| {
            tokens.is_empty()
                || tokens_match_any(
                    &[
                        &row.label_lower,
                        &row.category_label_lower,
                        &row.action_id_lower,
                        row.formatted_lower.as_deref().unwrap_or(""),
                        row.context_lower.as_deref().unwrap_or(""),
                    ],
                    tokens,
                )
        })
        .map(|(idx, _)| idx)
        .collect();

    if sort_column != SortColumn::Default {
        let descending = sort_direction == SortDirection::Desc;

        indices.sort_by(|&ia, &ib| {
            let a = &rows[ia];
            let b = &rows[ib];

            match sort_column {
                SortColumn::Default => a.spec_index.cmp(&b.spec_index),
                SortColumn::Command => {
                    let ord = a.label_lower.cmp(&b.label_lower);
                    let ord = if descending { ord.reverse() } else { ord };
                    ord.then_with(|| a.category_label_lower.cmp(&b.category_label_lower))
                        .then_with(|| a.spec_index.cmp(&b.spec_index))
                }
                SortColumn::Keybinding => match (&a.formatted_lower, &b.formatted_lower) {
                    (Some(ka), Some(kb)) => {
                        let ord = ka.cmp(kb);
                        if descending { ord.reverse() } else { ord }
                    }
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => Ordering::Equal,
                }
                .then_with(|| a.label_lower.cmp(&b.label_lower)),
                SortColumn::Source => {
                    let ord = b.is_modified.cmp(&a.is_modified);
                    let ord = if descending { ord.reverse() } else { ord };
                    ord.then_with(|| a.spec_index.cmp(&b.spec_index))
                }
            }
        });
    }

    indices
}

pub(crate) struct ShortcutsSettingsPanel {
    store: Entity<AppState>,
    search_input: Entity<TextInputView>,
    recorder_focus: FocusHandle,
    scroll_handle: ScrollHandle,
    filter: ShortcutFilter,
    sort_column: SortColumn,
    sort_direction: SortDirection,
    selected_action: Option<&'static str>,
    capture_mode: Option<CaptureMode>,
    context_menu: AnimatedPresence<ShortcutContextMenu>,
    prepared_cache: Option<PreparedShortcutsCache>,
    visible_cache: IndexedFilterCache<ShortcutsFilterKey>,
    blur_sub: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for ShortcutsSettingsPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.recorder_focus.clone()
    }
}

impl ShortcutsSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            TextInputView::with_search(tr!(cx, "shortcuts.search_placeholder"), cx)
                .height(UiSize::Sm.height())
        });

        let search_sub = cx.subscribe(&search_input, |_this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        });

        let mut subscriptions = observe_section_revisions_with_locale(
            &store,
            &overlays,
            SettingsSection::Shortcuts,
            AppState::settings_revision,
            cx,
            |_, _, _| {},
            |this, cx| {
                let placeholder = tr!(cx, "shortcuts.search_placeholder");
                this.search_input
                    .update(cx, |input, cx| input.set_placeholder(placeholder, cx));
            },
        );

        // Intercept keystrokes before GPUI's keymap runs so recording an already-bound global
        // shortcut captures the combo instead of triggering the bound action.
        let weak_panel = cx.weak_entity();

        let keystroke_sub = cx.intercept_keystrokes(move |event, _window, cx| {
            let handled = weak_panel
                .update(cx, |panel, cx| {
                    panel.handle_captured_keystroke(&event.keystroke, cx)
                })
                .unwrap_or(false);

            if handled {
                cx.stop_propagation();
            }
        });

        let release_sub = cx.on_release(|this, cx| {
            if this.capture_mode.take().is_some() {
                set_global_shortcuts_paused(false, cx);
            }
        });

        subscriptions.extend([search_sub, keystroke_sub, release_sub]);

        Self {
            store,
            search_input,
            recorder_focus: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            filter: ShortcutFilter::All,
            sort_column: SortColumn::Default,
            sort_direction: SortDirection::Asc,
            selected_action: None,
            capture_mode: None,
            context_menu: AnimatedPresence::closed(),
            prepared_cache: None,
            visible_cache: IndexedFilterCache::default(),
            blur_sub: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.stop_capture(cx);
        self.context_menu.close_immediately(cx);
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.stop_capture(cx) {
            return true;
        }
        if self.context_menu.is_open() {
            self.close_context_menu(cx);
            return true;
        }

        false
    }

    #[cfg(test)]
    pub(crate) fn recording_action_for_test(&self) -> Option<&'static str> {
        match self.capture_mode {
            Some(CaptureMode::BindAction(id)) => Some(id),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn selected_action_for_test(&self) -> Option<&'static str> {
        self.selected_action
    }

    fn ensure_blur_subscription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.blur_sub.is_none() {
            self.blur_sub = Some(
                cx.on_blur(&self.recorder_focus, window, |this, _window, cx| {
                    this.stop_capture(cx);
                }),
            );
        }
    }

    fn begin_recording(
        &mut self,
        action_id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_context_menu(cx);

        if self.capture_mode == Some(CaptureMode::BindAction(action_id))
            && self.selected_action == Some(action_id)
        {
            window.focus(&self.recorder_focus, cx);
            return;
        }

        self.selected_action = Some(action_id);
        self.capture_mode = Some(CaptureMode::BindAction(action_id));
        set_global_shortcuts_paused(true, cx);
        self.ensure_blur_subscription(window, cx);
        window.focus(&self.recorder_focus, cx);
        cx.notify();
    }

    fn toggle_key_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.capture_mode, Some(CaptureMode::SearchByKeys)) {
            self.stop_capture(cx);
            return;
        }

        self.close_context_menu(cx);
        self.capture_mode = Some(CaptureMode::SearchByKeys);
        set_global_shortcuts_paused(true, cx);
        self.ensure_blur_subscription(window, cx);
        window.focus(&self.recorder_focus, cx);
        cx.notify();
    }

    fn stop_capture(&mut self, cx: &mut Context<Self>) -> bool {
        if self.capture_mode.take().is_some() {
            set_global_shortcuts_paused(false, cx);
            cx.notify();
            return true;
        }

        false
    }

    fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );
    }

    fn toggle_sort(&mut self, column: SortColumn, cx: &mut Context<Self>) {
        self.stop_capture(cx);
        self.close_context_menu(cx);

        if self.sort_column != column {
            self.sort_column = column;
            self.sort_direction = SortDirection::Asc;
        } else if self.sort_direction == SortDirection::Asc {
            self.sort_direction = SortDirection::Desc;
        } else {
            self.sort_column = SortColumn::Default;
            self.sort_direction = SortDirection::Asc;
        }

        cx.notify();
    }

    fn apply_search_text(&mut self, query: impl AsRef<str>, cx: &mut Context<Self>) {
        let query = query.as_ref();
        let filter_changed = self.filter != ShortcutFilter::All;
        let query_changed = self.search_input.read(cx).text() != query;

        if !filter_changed && !query_changed {
            return;
        }

        self.filter = ShortcutFilter::All;

        if query_changed {
            self.search_input.update(cx, |input, cx| {
                input.set_value(query, cx);
            });
        }

        cx.notify();
    }

    fn handle_captured_keystroke(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(mode) = self.capture_mode else {
            return false;
        };

        let key = keystroke.key.as_str();
        let no_mods = !keystroke.modifiers.platform
            && !keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.shift;

        if key == "escape" && no_mods {
            self.stop_capture(cx);
            return true;
        }

        match mode {
            CaptureMode::BindAction(action_id) => {
                if matches!(key, "backspace" | "delete") && no_mods {
                    self.stop_capture(cx);
                    self.store.update(cx, |store, cx| {
                        store.set_keybinding(action_id, None, cx);
                    });
                    return true;
                }

                let os = cx.platform_info().os;

                if let Some(spec) = keystroke_to_shortcut_spec(keystroke, os) {
                    self.stop_capture(cx);
                    self.store.update(cx, |store, cx| {
                        store.set_keybinding(action_id, Some(spec), cx);
                    });
                }

                true
            }
            CaptureMode::SearchByKeys => {
                if matches!(key, "backspace" | "delete") && no_mods {
                    self.stop_capture(cx);
                    self.apply_search_text("", cx);
                    return true;
                }

                let os = cx.platform_info().os;

                if let Some(spec) = keystroke_to_shortcut_spec(keystroke, os)
                    && let Some(formatted) = format_shortcut_for_os(&spec, os)
                {
                    self.stop_capture(cx);
                    self.apply_search_text(formatted, cx);
                }

                true
            }
        }
    }

    fn handle_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.handle_captured_keystroke(&event.keystroke, cx) {
            cx.stop_propagation();
        }
    }

    fn handle_list_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.capture_mode.is_some() || !self.recorder_focus.is_focused(window) {
            return;
        }

        let os = cx.platform_info().os;
        let visible_rows = self.visible_action_ids(os, cx);

        if visible_rows.is_empty() {
            return;
        }

        let current_pos = self
            .selected_action
            .and_then(|sel| visible_rows.iter().position(|&(id, _)| id == sel));

        if let Some(nav) = parse_menu_nav_key(event) {
            match nav {
                MenuNavAction::Move(delta) => {
                    if let Some(next_pos) =
                        step_selectable_index(visible_rows.len(), current_pos, delta, |_| true)
                    {
                        self.select_visible_row(visible_rows[next_pos].0, next_pos, cx);
                        cx.stop_propagation();
                    }
                }
                MenuNavAction::First => {
                    if let Some(next_pos) =
                        edge_selectable_index(visible_rows.len(), false, |_| true)
                    {
                        self.select_visible_row(visible_rows[next_pos].0, next_pos, cx);
                        cx.stop_propagation();
                    }
                }
                MenuNavAction::Last => {
                    if let Some(next_pos) =
                        edge_selectable_index(visible_rows.len(), true, |_| true)
                    {
                        self.select_visible_row(visible_rows[next_pos].0, next_pos, cx);
                        cx.stop_propagation();
                    }
                }
                MenuNavAction::Confirm => {
                    if let Some(action_id) = self.selected_action {
                        self.begin_recording(action_id, window, cx);
                        cx.stop_propagation();
                    }
                }
                MenuNavAction::Dismiss => {}
            }

            return;
        }

        let m = event.keystroke.modifiers;
        let no_mods = !m.shift && !m.control && !m.alt && !m.platform;

        if no_mods
            && matches!(event.keystroke.key.as_str(), "backspace" | "delete")
            && let Some(pos) = current_pos
        {
            let (action_id, has_binding) = visible_rows[pos];

            if has_binding {
                self.store.update(cx, |store, cx| {
                    store.set_keybinding(action_id, None, cx);
                });
                cx.stop_propagation();
            }
        }
    }

    fn select_visible_row(
        &mut self,
        action_id: &'static str,
        visible_index: usize,
        cx: &mut Context<Self>,
    ) {
        self.close_context_menu(cx);
        let changed = self.selected_action != Some(action_id);
        self.selected_action = Some(action_id);
        self.scroll_handle.scroll_to_item(visible_index);

        if changed {
            cx.notify();
        }
    }

    fn visible_action_ids(&mut self, os: OperatingSystem, cx: &App) -> Vec<(&'static str, bool)> {
        let filter_key = self.ensure_prepared_cache(os, cx);
        let raw_query = self.search_input.read(cx).text().to_string();

        let Some(cache) = &self.prepared_cache else {
            return Vec::new();
        };

        let filter = self.filter;
        let sort_col = self.sort_column;
        let sort_dir = self.sort_direction;

        let (visible_indices, ()) =
            self.visible_cache
                .get_or_compute(filter_key, &raw_query, |tokens| {
                    (
                        filter_and_sort_shortcut_rows(
                            &cache.rows,
                            filter,
                            sort_col,
                            sort_dir,
                            tokens,
                        ),
                        (),
                    )
                });

        visible_indices
            .iter()
            .map(|&idx| {
                let row = &cache.rows[idx];
                (row.action_id, row.has_binding)
            })
            .collect()
    }

    fn ensure_prepared_cache(&mut self, os: OperatingSystem, cx: &App) -> ShortcutsFilterKey {
        let settings_revision = self.store.read(cx).settings_revision();
        let locale = cx.ui_locale();

        let filter_key = (
            settings_revision,
            locale,
            os,
            self.filter,
            self.sort_column,
            self.sort_direction,
        );

        let valid = self.prepared_cache.as_ref().is_some_and(|cache| {
            cache.settings_revision == settings_revision && cache.locale == locale && cache.os == os
        });

        if valid {
            return filter_key;
        }

        let store_ref = self.store.read(cx);
        let overrides = &store_ref.preferences().keybindings;
        let conflicts = find_shortcut_conflicts(overrides, os);
        let modified_count = overrides.len();
        let conflict_count = conflicts.len();
        let labels_by_id: HashMap<&'static str, SharedString> = SHORTCUT_SPECS
            .iter()
            .map(|spec| (spec.id, translate_in_app(cx, spec.label_key)))
            .collect();
        let mut rows = Vec::with_capacity(SHORTCUT_SPECS.len());

        for (spec_index, spec) in SHORTCUT_SPECS.iter().enumerate() {
            if !is_action_supported_on_os(spec.id, os) {
                continue;
            }

            let label = labels_by_id
                .get(spec.id)
                .cloned()
                .unwrap_or_else(|| translate_in_app(cx, spec.label_key));
            let category_label = translate_in_app(cx, spec.category.label_key());
            let category_label_lower = category_label.to_ascii_lowercase();
            let category_prefix = SharedString::from(format!("{category_label} ·"));

            let resolved_spec = resolve_shortcut_for_os(spec.id, overrides, os);
            let has_binding = resolved_spec.is_some();
            let formatted_string = resolved_spec
                .as_deref()
                .and_then(|s| format_shortcut_for_os(s, os));
            let formatted_lower = formatted_string.as_deref().map(str::to_ascii_lowercase);
            let formatted = formatted_string.map(SharedString::from);

            let key_tokens = resolved_spec
                .as_deref()
                .and_then(|s| format_shortcut_tokens_for_os(s, os))
                .map(|chords| {
                    Rc::from(
                        chords
                            .into_iter()
                            .map(|chord| chord.into_iter().map(SharedString::from).collect())
                            .collect::<Vec<Vec<SharedString>>>(),
                    )
                });

            let is_modified = overrides.contains_key(spec.id);

            let conflict_badge = conflicts.get(spec.id).map(|peers| {
                let peer_names: Vec<&str> = peers
                    .iter()
                    .filter_map(|peer_id| labels_by_id.get(peer_id).map(SharedString::as_ref))
                    .collect();
                tr!(cx, "shortcuts.conflict_with", other = peer_names.join(", "))
            });

            let context_chip = spec.context.map(|ctx| short_context_label(ctx, cx));
            let context_lower = spec.context.map(str::to_ascii_lowercase);

            let mut tooltip_parts = vec![spec.id.to_string()];

            if let Some(ctx) = spec.context {
                tooltip_parts.push(ctx.to_string());
            }
            if let Some(conflict) = &conflict_badge {
                tooltip_parts.push(conflict.to_string());
            }

            let command_tooltip = SharedString::from(tooltip_parts.join(" · "));

            rows.push(PreparedShortcutRow {
                spec_index,
                row_group: SharedString::from(format!("shortcut-row-g-{spec_index}")),
                action_id: spec.id,
                action_id_lower: spec.id.to_ascii_lowercase(),
                category_prefix,
                category_label_lower,
                label_lower: label.to_ascii_lowercase(),
                label,
                context_chip,
                context_lower,
                has_binding,
                formatted,
                formatted_lower,
                key_tokens,
                is_modified,
                conflict_badge,
                command_tooltip,
            });
        }

        self.prepared_cache = Some(PreparedShortcutsCache {
            settings_revision,
            locale,
            os,
            modified_count,
            conflict_count,
            rows,
        });

        self.visible_cache.invalidate();

        filter_key
    }

    #[cfg(test)]
    fn ensure_visible_indices(&mut self, os: OperatingSystem, cx: &App) -> &[usize] {
        let key = self.ensure_prepared_cache(os, cx);
        let raw_query = self.search_input.read(cx).text().to_string();

        let rows = &self
            .prepared_cache
            .as_ref()
            .expect("prepared cache populated above")
            .rows;

        let filter = self.filter;
        let sort_col = self.sort_column;
        let sort_dir = self.sort_direction;

        self.visible_cache
            .get_or_compute(key, &raw_query, |tokens| {
                (
                    filter_and_sort_shortcut_rows(rows, filter, sort_col, sort_dir, tokens),
                    (),
                )
            })
            .0
    }

    fn render_column_header(
        &self,
        id: &'static str,
        label: SharedString,
        column: SortColumn,
        align_right: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let active = self.sort_column == column;
        let fg = if active { theme.accent } else { theme.fg_muted };
        let hover_fg = theme.fg_primary;

        let mut inner = h_stack(4.0)
            .id(id)
            .debug_selector(move || id.to_string())
            .h_full()
            .cursor_pointer()
            .text_size(px(11.0))
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(fg)
            .hover(move |s| s.text_color(hover_fg))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.toggle_sort(column, cx);
            }));

        if align_right {
            inner = inner.justify_end();
        }

        inner = inner.child(label);

        if active {
            let icon = match self.sort_direction {
                SortDirection::Asc => IconName::ChevronUp,
                SortDirection::Desc => IconName::ChevronDown,
            };

            inner = inner.child(Icon::new(icon).size(px(11.5)).color(theme.accent));
        }

        inner.into_any_element()
    }

    fn render_context_menu(
        &self,
        os: OperatingSystem,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (menu, is_open) = self.context_menu.current()?;
        let action_id = menu.action_id;
        let position = menu.position;

        let (has_binding, is_modified, formatted) = self
            .prepared_cache
            .as_ref()
            .and_then(|cache| cache.rows.iter().find(|r| r.action_id == action_id))
            .map(|r| (r.has_binding, r.is_modified, r.formatted.clone()))
            .unwrap_or((false, false, None));

        let weak_edit = cx.weak_entity();
        let weak_unbind = cx.weak_entity();
        let weak_reset = cx.weak_entity();
        let weak_same = cx.weak_entity();
        let weak_dismiss = cx.weak_entity();
        let store_unbind = self.store.clone();
        let store_reset = self.store.clone();

        let del_shortcut = if os == OperatingSystem::Mac {
            "⌫"
        } else {
            "Del"
        };

        let mut items = vec![
            ContextMenuItem::action(tr!(cx, "shortcuts.action_edit"), move |window, cx| {
                let _ = weak_edit.update(cx, |this, cx| {
                    this.begin_recording(action_id, window, cx);
                });
            })
            .with_icon(IconName::Pencil)
            .with_shortcut("Enter")
            .with_debug_selector("shortcut-menu-edit"),
            ContextMenuItem::action(tr!(cx, "shortcuts.action_unbind"), move |_window, cx| {
                let _ = weak_unbind.update(cx, |this, cx| {
                    this.stop_capture(cx);
                });
                store_unbind.update(cx, |store, cx| {
                    store.set_keybinding(action_id, None, cx);
                });
            })
            .with_icon(IconName::X)
            .with_shortcut(del_shortcut)
            .disabled(!has_binding)
            .with_debug_selector("shortcut-menu-unbind"),
            ContextMenuItem::action(tr!(cx, "shortcuts.action_reset"), move |_window, cx| {
                let _ = weak_reset.update(cx, |this, cx| {
                    this.stop_capture(cx);
                });
                store_reset.update(cx, |store, cx| {
                    store.reset_keybinding(action_id, cx);
                });
            })
            .with_icon(IconName::RotateCcw)
            .disabled(!is_modified)
            .with_debug_selector("shortcut-menu-reset"),
            ContextMenuItem::Separator,
            ContextMenuItem::action(tr!(cx, "shortcuts.action_copy_id"), move |_window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(action_id.to_string()));
            })
            .with_icon(IconName::Copy)
            .with_debug_selector("shortcut-menu-copy-id"),
        ];

        let same_query = formatted.clone();

        items.push(
            ContextMenuItem::action(tr!(cx, "shortcuts.action_show_same"), move |_window, cx| {
                if let Some(query) = same_query.as_ref() {
                    let _ = weak_same.update(cx, |this, cx| {
                        this.stop_capture(cx);
                        this.apply_search_text(query.as_ref(), cx);
                    });
                }
            })
            .with_icon(IconName::Search)
            .disabled(formatted.is_none())
            .with_debug_selector("shortcut-menu-show-same"),
        );

        let menu_epoch = self.context_menu.open_epoch();

        Some(
            ContextMenu::new("shortcut-row-context-menu", position, items)
                .min_width(px(210.0))
                .priority(SETTINGS_SELECT_PRIORITY)
                .open(is_open)
                .transition_key(menu_epoch)
                .on_dismiss(move |_window, cx| {
                    let _ = weak_dismiss.update(cx, |this, cx| {
                        if this.context_menu.open_epoch() == menu_epoch {
                            this.close_context_menu(cx);
                        }
                    });
                })
                .into_any_element(),
        )
    }
}

impl Render for ShortcutsSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let os = cx.platform_info().os;
        let filter_key = self.ensure_prepared_cache(os, cx);
        let store_send = self.store.clone();
        let store_reset_all = self.store.clone();
        let entity_send = cx.entity().downgrade();
        let entity_filter = cx.entity().downgrade();

        let (modified_count, conflict_count) = self
            .prepared_cache
            .as_ref()
            .map_or((0, 0), |cache| (cache.modified_count, cache.conflict_count));

        let col_cmd_header = self.render_column_header(
            "shortcuts-col-command",
            tr!(cx, "shortcuts.col_command"),
            SortColumn::Command,
            false,
            cx,
        );

        let col_key_header = self.render_column_header(
            "shortcuts-col-keybinding",
            tr!(cx, "shortcuts.col_keybinding"),
            SortColumn::Keybinding,
            false,
            cx,
        );

        let col_src_header = self.render_column_header(
            "shortcuts-col-source",
            tr!(cx, "shortcuts.col_source"),
            SortColumn::Source,
            true,
            cx,
        );

        let context_menu = self.render_context_menu(os, cx);

        let theme = cx.theme();

        // 1. Compact single-line Send Message preference strip above the table.
        let send_bar = {
            let store_ref = self.store.read(cx);

            let bind = PrefsBinder::custom(store_ref.preferences(), move |patch, _window, cx| {
                let _ = entity_send.update(cx, |this, cx| {
                    this.stop_capture(cx);
                });
                store_send.update(cx, |store, cx| {
                    store.patch_preferences(patch, cx);
                });
            });
            let control = send_shortcut_control(&bind, "shortcuts-send-key", true, cx);

            h_between_gap(12.0)
                .w_full()
                .flex_shrink_0()
                .pad_xy(14.0, 6.0)
                .surface(12.0, theme.border_subtle, theme.bg_panel)
                .child(
                    text_el(12.5, theme.fg_primary, tr!(cx, "settings.send_message"))
                        .font_weight(FontWeight::MEDIUM),
                )
                .child(control)
        };

        // 2. Sticky search + key-lookup + filter + reset toolbar.
        let format_filter_tab = |base: SharedString, count: usize| {
            if count > 0 {
                SharedString::from(format!("{base} ({count})"))
            } else {
                base
            }
        };

        let modified_tab_label =
            format_filter_tab(tr!(cx, "shortcuts.filter_modified"), modified_count);
        let conflict_tab_label =
            format_filter_tab(tr!(cx, "shortcuts.filter_conflicts"), conflict_count);
        let searching_by_keys = matches!(self.capture_mode, Some(CaptureMode::SearchByKeys));

        let toolbar = h_stack(8.0)
            .w_full()
            .flex_shrink_0()
            .child(
                h_stack(4.0)
                    .flex_min_w_0()
                    .child(
                        div()
                            .flex_min_w_0()
                            .capture_any_mouse_down(cx.listener(|this, _event, _window, cx| {
                                this.stop_capture(cx);
                                this.close_context_menu(cx);
                            }))
                            .child(self.search_input.clone()),
                    )
                    .child(
                        IconButton::new("shortcuts-record-search", IconName::Keyboard)
                            .debug_selector(|| "shortcuts-record-search".to_string())
                            .size(UiSize::Sm)
                            .outline()
                            .accent_selected(searching_by_keys)
                            .tooltip_text(tr!(cx, "shortcuts.record_keys_search"))
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.toggle_key_search(window, cx);
                            })),
                    ),
            )
            .child(
                h_stack(6.0)
                    .flex_shrink_0()
                    .child(
                        SegmentedControl::for_value(
                            "shortcuts-filter",
                            &[
                                (ShortcutFilter::All, tr!(cx, "shortcuts.filter_all")),
                                (ShortcutFilter::Modified, modified_tab_label),
                                (ShortcutFilter::Conflicts, conflict_tab_label),
                            ],
                            self.filter,
                            move |next, _window, cx| {
                                let _ = entity_filter.update(cx, |this, cx| {
                                    this.stop_capture(cx);
                                    this.close_context_menu(cx);

                                    if this.filter != next {
                                        this.filter = next;
                                        cx.notify();
                                    }
                                });
                            },
                        )
                        .compact(true),
                    )
                    .child(
                        Button::new("shortcuts-reset-all", tr!(cx, "shortcuts.reset_all"))
                            .size(UiSize::Sm)
                            .secondary()
                            .icon(IconName::RotateCcw)
                            .disabled(modified_count == 0)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.stop_capture(cx);
                                this.close_context_menu(cx);
                                store_reset_all.update(cx, |store, cx| {
                                    store.reset_all_keybindings(cx);
                                });
                            })),
                    ),
            );

        // 3. Sortable sticky table header inside a single rounded hairline container.
        let header_row = h_stack(12.0)
            .w_full()
            .h(px(30.0))
            .flex_shrink_0()
            .pl(px(12.0))
            .pr(px(16.0))
            .bg(theme.bg_frame)
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(div().flex_min_w_0().h_full().child(col_cmd_header))
            .child(
                div()
                    .w(px(KEYBINDING_COL_WIDTH_PX))
                    .flex_shrink_0()
                    .h_full()
                    .child(col_key_header),
            )
            .child(
                div()
                    .w(px(SOURCE_COL_WIDTH_PX))
                    .flex_shrink_0()
                    .h_full()
                    .child(col_src_header),
            );

        // 4. Dense zebra-striped single-line rows.
        let raw_query = self.search_input.read(cx).text().to_string();

        let zebra_bg = if theme.is_dark() {
            theme.bg_control.opacity(0.32)
        } else {
            theme.bg_control.opacity(0.42)
        };

        let row_hover_bg = theme.bg_control.opacity(0.85);
        let key_hover_bg = theme.bg_control_hover;
        let source_default_label = tr!(cx, "shortcuts.source_default");
        let source_user_label = tr!(cx, "shortcuts.source_user");
        let conflict_short_label = tr!(cx, "shortcuts.conflict_badge");
        let action_edit_tip = tr!(cx, "shortcuts.action_edit");
        let action_unbind_tip = tr!(cx, "shortcuts.action_unbind");
        let action_reset_tip = tr!(cx, "shortcuts.action_reset");
        let press_keys_label = tr!(cx, "shortcuts.press_keys");
        let unbound_tip = tr!(cx, "shortcuts.unbound");

        let mut row_elements: Vec<AnyElement> = Vec::new();

        if let Some(cache) = &self.prepared_cache {
            let filter = self.filter;
            let sort_col = self.sort_column;
            let sort_dir = self.sort_direction;

            let (visible_indices, ()) =
                self.visible_cache
                    .get_or_compute(filter_key, &raw_query, |tokens| {
                        (
                            filter_and_sort_shortcut_rows(
                                &cache.rows,
                                filter,
                                sort_col,
                                sort_dir,
                                tokens,
                            ),
                            (),
                        )
                    });

            row_elements.reserve(visible_indices.len());

            for (vis_idx, &row_idx) in visible_indices.iter().enumerate() {
                let row = &cache.rows[row_idx];
                let spec_index = row.spec_index;
                let action_id = row.action_id;
                let is_recording = matches!(self.capture_mode, Some(CaptureMode::BindAction(id)) if id == action_id);
                let is_selected = self.selected_action == Some(action_id);
                let is_highlighted = is_recording || is_selected;
                let row_group = row.row_group.clone();

                // Column 1: Muted category prefix + single-line command title + optional scope/conflict chips.
                let mut command_cell = h_stack(6.0)
                    .id(("shortcut-cmd-cell", spec_index))
                    .flex_min_w_0()
                    .h_full()
                    .tooltip(tooltip_text(row.command_tooltip.clone()))
                    .child(shrink0_text(
                        12.0,
                        theme.fg_muted,
                        row.category_prefix.clone(),
                    ))
                    .child(
                        trunc_text(12.5, theme.fg_primary, row.label.clone()).font_weight(
                            if is_highlighted {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            },
                        ),
                    );

                if let Some(context_chip) = &row.context_chip {
                    command_cell =
                        command_cell.child(Badge::new(context_chip.clone()).compact().bordered());
                }

                if row.conflict_badge.is_some() {
                    command_cell = command_cell.child(
                        Badge::new(conflict_short_label.clone())
                            .tone(UiTone::Warn)
                            .icon(IconName::TriangleAlert)
                            .compact(),
                    );
                }

                // Column 2: Clean separated keycaps (or inline accent recording pill).
                let keybinding_trigger: AnyElement = if is_recording {
                    div()
                        .id(("shortcut-record-btn", spec_index))
                        .debug_selector(move || format!("shortcut-record:{action_id}"))
                        .h(px(22.0))
                        .px(px(8.0))
                        .flex()
                        .items_center()
                        .surface(6.0, theme.accent, theme.accent_soft)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.accent)
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            cx.stop_propagation();
                            this.stop_capture(cx);
                        }))
                        .child(press_keys_label.clone())
                        .into_any_element()
                } else {
                    let visual: AnyElement = if let Some(tokens) = &row.key_tokens {
                        KbdChord::from_shared(Rc::clone(tokens)).into_any_element()
                    } else {
                        text_el(12.0, theme.fg_muted.opacity(0.65), "—")
                            .px(px(4.0))
                            .into_any_element()
                    };

                    let mut slot = div()
                        .id(("shortcut-record-btn", spec_index))
                        .debug_selector(move || format!("shortcut-record:{action_id}"))
                        .flex()
                        .items_center()
                        .h(px(24.0))
                        .px(px(4.0))
                        .ml(px(-4.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(key_hover_bg))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _event, window, cx| {
                            cx.stop_propagation();
                            this.begin_recording(action_id, window, cx);
                        }))
                        .child(visual);

                    if !row.has_binding {
                        slot = slot.tooltip(tooltip_text(unbound_tip.clone()));
                    }

                    slot.into_any_element()
                };

                let keybinding_cell = div()
                    .w(px(KEYBINDING_COL_WIDTH_PX))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .child(keybinding_trigger);

                // Column 3: Source indicator at rest; hover reveals edit / unbind / reset icons with 0 redraws.
                let source_cell: AnyElement = if is_recording {
                    div()
                        .w(px(SOURCE_COL_WIDTH_PX))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_end()
                        .child(
                            IconButton::new(("shortcut-cancel-rec", spec_index), IconName::X)
                                .size(UiSize::Xs)
                                .ghost()
                                .stop_propagation()
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    cx.stop_propagation();
                                    this.stop_capture(cx);
                                })),
                        )
                        .into_any_element()
                } else {
                    let source_label: AnyElement = if row.is_modified {
                        h_stack(5.0)
                            .child(StatusDot::new(UiTone::Accent).size(6.0))
                            .child(
                                text_el(11.5, theme.accent, source_user_label.clone())
                                    .font_weight(FontWeight::MEDIUM),
                            )
                            .into_any_element()
                    } else {
                        text_el(11.5, theme.fg_muted, source_default_label.clone())
                            .into_any_element()
                    };

                    let mut hover_actions = div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(2.0))
                        .opacity(0.0)
                        .group_hover(row_group.clone(), |s| s.opacity(1.0))
                        .child(
                            IconButton::new(("shortcut-edit", spec_index), IconName::Pencil)
                                .size(UiSize::Xs)
                                .ghost()
                                .stop_propagation()
                                .tooltip_text(action_edit_tip.clone())
                                .on_click(cx.listener(move |this, _event, window, cx| {
                                    cx.stop_propagation();
                                    this.begin_recording(action_id, window, cx);
                                })),
                        );

                    if row.has_binding {
                        let store_unbind = self.store.clone();

                        hover_actions = hover_actions.child(
                            IconButton::new(("shortcut-unbind", spec_index), IconName::X)
                                .size(UiSize::Xs)
                                .ghost()
                                .stop_propagation()
                                .tooltip_text(action_unbind_tip.clone())
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    cx.stop_propagation();
                                    this.stop_capture(cx);
                                    store_unbind.update(cx, |store, cx| {
                                        store.set_keybinding(action_id, None, cx);
                                    });
                                })),
                        );
                    }

                    if row.is_modified {
                        let store_reset = self.store.clone();

                        hover_actions = hover_actions.child(
                            IconButton::new(("shortcut-reset", spec_index), IconName::RotateCcw)
                                .size(UiSize::Xs)
                                .ghost()
                                .stop_propagation()
                                .tooltip_text(action_reset_tip.clone())
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    cx.stop_propagation();
                                    this.stop_capture(cx);
                                    store_reset.update(cx, |store, cx| {
                                        store.reset_keybinding(action_id, cx);
                                    });
                                })),
                        );
                    }

                    div()
                        .w(px(SOURCE_COL_WIDTH_PX))
                        .flex_shrink_0()
                        .h_full()
                        .relative()
                        .flex()
                        .items_center()
                        .justify_end()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .group_hover(row_group.clone(), |s| s.opacity(0.0))
                                .child(source_label),
                        )
                        .child(hover_actions)
                        .into_any_element()
                };

                let mut row_el = h_stack(12.0)
                    .id(("shortcut-row", spec_index))
                    .debug_selector(move || format!("shortcut-row:{action_id}"))
                    .group(row_group)
                    .relative()
                    .w_full()
                    .h(px(ROW_HEIGHT_PX))
                    .flex_shrink_0()
                    .pl(px(12.0))
                    .pr(px(16.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.close_context_menu(cx);

                        if event.click_count() >= 2 {
                            this.begin_recording(action_id, window, cx);
                            return;
                        }

                        this.stop_capture(cx);
                        window.focus(&this.recorder_focus, cx);

                        if this.selected_action != Some(action_id) {
                            this.selected_action = Some(action_id);
                            cx.notify();
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                            cx.stop_propagation();
                            this.stop_capture(cx);
                            this.selected_action = Some(action_id);

                            this.context_menu.open(
                                ShortcutContextMenu {
                                    action_id,
                                    position: event.position,
                                },
                                cx,
                            );
                        }),
                    );

                if is_highlighted {
                    row_el = row_el.bg(theme.accent_soft).child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(2.0))
                            .bg(theme.accent),
                    );
                } else if vis_idx % 2 == 1 {
                    row_el = row_el.bg(zebra_bg).hover(move |s| s.bg(row_hover_bg));
                } else {
                    row_el = row_el.hover(move |s| s.bg(row_hover_bg));
                }

                row_el = row_el
                    .child(command_cell)
                    .child(keybinding_cell)
                    .child(source_cell);

                row_elements.push(row_el.into_any_element());
            }
        }

        let table_body: AnyElement = if row_elements.is_empty() {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.0))
                .child(EmptyState::new(
                    IconName::Keyboard,
                    tr!(cx, "shortcuts.empty_filter"),
                ))
                .into_any_element()
        } else {
            ScrollArea::new("shortcuts-list-scroll", self.scroll_handle.clone())
                .debug_selector(|| "shortcuts-list-scroll".to_string())
                .children(row_elements)
                .into_any_element()
        };

        let table_card = v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .surface(12.0, theme.border_subtle, theme.bg_panel)
            .overflow_hidden()
            .child(header_row)
            .child(table_body);

        let mut root = v_stack(10.0)
            .id("shortcuts-settings-panel")
            .size_full()
            .min_w_0()
            .min_h_0()
            .px(px(24.0))
            .pt(px(16.0))
            .pb(px(18.0))
            .track_focus(&self.recorder_focus)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_capture_key_down(event, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_list_key_down(event, window, cx);
            }))
            .child(send_bar)
            .child(toolbar);

        match self.capture_mode {
            Some(CaptureMode::BindAction(_)) => {
                root = root.child(
                    Banner::new(UiTone::Accent, tr!(cx, "shortcuts.recording_hint"))
                        .icon(IconName::Keyboard)
                        .compact(),
                );
            }
            Some(CaptureMode::SearchByKeys) => {
                root = root.child(
                    Banner::new(UiTone::Accent, tr!(cx, "shortcuts.record_keys_search_hint"))
                        .icon(IconName::Keyboard)
                        .compact(),
                );
            }
            None => {}
        }

        root = root.child(table_card);

        if let Some(menu) = context_menu {
            root = root.child(menu);
        }

        root
    }
}

fn short_context_label(context: &'static str, cx: &App) -> SharedString {
    if context == "Workspace && !Terminal" {
        tr!(cx, "shortcuts.context_non_terminal")
    } else {
        SharedString::new_static(context)
    }
}

fn is_action_supported_on_os(action_id: &str, os: OperatingSystem) -> bool {
    os == OperatingSystem::Mac || !matches!(action_id, ACTION_APP_HIDE | ACTION_APP_HIDE_OTHERS)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::TestAppContext;
    use nmd_storage::preferences::ThemePreference;

    use super::*;
    use crate::views::test_support::AppTestHarness;

    #[gpui::test]
    async fn prepared_shortcuts_cache_reuses_rows_across_search_and_updates_on_conflict(
        cx: &mut TestAppContext,
    ) {
        let mut h = AppTestHarness::new(cx);
        let store = h.store();
        let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));
        let panel = dialog.update(h.visual_cx, |d, cx| d.shortcuts_panel_for_test(cx));

        let (rows_ptr, total_visible) = panel.update(h.visual_cx, |p, cx| {
            let os = cx.platform_info().os;
            let total = p.ensure_visible_indices(os, cx).len();
            let cache = p.prepared_cache.as_ref().unwrap();
            assert_eq!(cache.conflict_count, 0);
            assert!(cache.rows.iter().any(|r| r.key_tokens.is_some()));
            (cache.rows.as_ptr(), total)
        });

        // Search, filter, and sort changes reuse the prepared row buffer without recomputing conflicts.
        panel.update(h.visual_cx, |p, cx| {
            let os = cx.platform_info().os;
            let search = p.search_input.clone();
            search.update(cx, |input, cx| input.set_value("settings", cx));

            let visible_len = p.ensure_visible_indices(os, cx).len();
            let cache = p.prepared_cache.as_ref().unwrap();
            assert_eq!(cache.rows.as_ptr(), rows_ptr);
            assert!(visible_len < total_visible);
            assert!(visible_len > 0);
        });

        // Sorting by Command orders visible rows alphabetically without rebuilding prepared rows.
        panel.update(h.visual_cx, |p, cx| {
            let os = cx.platform_info().os;
            let search = p.search_input.clone();
            search.update(cx, |input, cx| input.set_value("", cx));
            p.toggle_sort(SortColumn::Command, cx);

            let visible = p.ensure_visible_indices(os, cx).to_vec();
            let cache = p.prepared_cache.as_ref().unwrap();
            assert_eq!(cache.rows.as_ptr(), rows_ptr);

            for pair in visible.windows(2) {
                assert!(
                    cache.rows[pair[0]].label_lower <= cache.rows[pair[1]].label_lower,
                    "ascending command sort must order labels alphabetically"
                );
            }
        });

        // Creating a keybinding conflict bumps settings_revision and refreshes conflict badges.
        let first_id = SHORTCUT_SPECS[0].id;
        let second_id = SHORTCUT_SPECS[1].id;
        store.update(h.visual_cx, |s, cx| {
            s.set_keybinding(first_id, Some("ctrl-alt-k".to_string()), cx);
            s.set_keybinding(second_id, Some("ctrl-alt-k".to_string()), cx);
        });

        panel.update(h.visual_cx, |p, cx| {
            let os = cx.platform_info().os;
            let search = p.search_input.clone();
            search.update(cx, |input, cx| input.set_value("", cx));
            p.filter = ShortcutFilter::Conflicts;
            let visible = p.ensure_visible_indices(os, cx).to_vec();

            let cache = p.prepared_cache.as_ref().unwrap();
            assert_eq!(cache.conflict_count, 2);
            assert_eq!(visible.len(), 2);
            assert!(
                visible
                    .iter()
                    .all(|&idx| cache.rows[idx].conflict_badge.is_some())
            );
        });
    }

    #[gpui::test]
    async fn shortcuts_table_supports_keyboard_navigation_and_record_keys_search(
        cx: &mut TestAppContext,
    ) {
        let mut h = AppTestHarness::new(cx);
        let dialog = h.open_settings_section(SettingsSection::Shortcuts);
        let panel = dialog.update(h.visual_cx, |d, cx| d.shortcuts_panel_for_test(cx));

        // Clicking a row selects it and focuses the list for keyboard navigation.
        h.click("shortcut-row:chat.new");
        assert_eq!(
            panel.read_with(h.visual_cx, |p, _| p.selected_action_for_test()),
            Some("chat.new")
        );

        // Down arrow moves selection to the next shortcut, Enter starts recording, Esc cancels.
        h.visual_cx.simulate_keystrokes("down");
        h.park();
        assert_eq!(
            panel.read_with(h.visual_cx, |p, _| p.selected_action_for_test()),
            Some("chat.find")
        );

        h.visual_cx.simulate_keystrokes("enter");
        h.park();
        assert_eq!(
            panel.read_with(h.visual_cx, |p, _| p.recording_action_for_test()),
            Some("chat.find")
        );

        h.visual_cx.simulate_keystrokes("escape");
        h.park();
        assert_eq!(
            panel.read_with(h.visual_cx, |p, _| p.recording_action_for_test()),
            None
        );

        // Record-keys search captures an existing global shortcut into the search query.
        h.click("shortcuts-record-search");

        let chord = h.visual_cx.update(|_, cx| {
            if cx.platform_info().os == OperatingSystem::Mac {
                "cmd-k"
            } else {
                "ctrl-k"
            }
        });
        h.visual_cx.simulate_keystrokes(chord);
        h.park();

        let query = panel.read_with(h.visual_cx, |p, cx| {
            p.search_input.read(cx).text().to_string()
        });
        assert!(
            matches!(query.as_str(), "⌘K" | "Ctrl+K"),
            "record-keys search should populate formatted shortcut query, got {query:?}"
        );
    }

    #[gpui::test]
    async fn shortcuts_table_density_context_menu_and_delete_unbind(cx: &mut TestAppContext) {
        let mut h = AppTestHarness::new(cx);
        let store = h.store();
        let overlays = h.overlays();
        let dialog = h.open_settings_section(SettingsSection::Shortcuts);
        let panel = dialog.update(h.visual_cx, |d, cx| d.shortcuts_panel_for_test(cx));

        // Dense 32px rows fit at least 10 shortcuts simultaneously inside the 660px Settings modal.
        let scroll_bounds = h
            .bounds("shortcuts-list-scroll")
            .expect("shortcuts list scroll container must mount");

        let visible_first_screen = SHORTCUT_SPECS
            .iter()
            .filter(|spec| {
                h.bounds(&format!("shortcut-row:{}", spec.id))
                    .is_some_and(|b| b.bottom() <= scroll_bounds.bottom())
            })
            .count();

        assert!(
            visible_first_screen >= 10,
            "compact table must show at least 10 shortcuts on screen without scrolling, got {visible_first_screen}"
        );

        // Right-clicking a row opens the context menu above the Settings dialog, and Escape closes
        // only the menu without dismissing Settings.
        let row_bounds = h
            .bounds("shortcut-row:chat.new")
            .expect("chat.new row bounds");

        h.visual_cx.simulate_mouse_down(
            row_bounds.center(),
            MouseButton::Right,
            gpui::Modifiers::none(),
        );

        h.park();
        assert!(
            h.bounds("shortcut-row-context-menu").is_some(),
            "right-clicking a shortcut row must open its context menu"
        );

        // Copy Command ID writes `chat.new` to the clipboard and closes the menu.
        h.click("shortcut-menu-copy-id");
        let copied = h
            .visual_cx
            .read_from_clipboard()
            .and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("chat.new"));

        // Re-open menu and verify Escape dismisses only the context menu.
        h.visual_cx.simulate_mouse_down(
            row_bounds.center(),
            MouseButton::Right,
            gpui::Modifiers::none(),
        );

        h.park();
        assert!(h.bounds("shortcut-row-context-menu").is_some());
        h.visual_cx.simulate_keystrokes("escape");
        h.park();
        assert!(overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));
        assert!(!panel.read_with(h.visual_cx, |p, _| p.context_menu.is_open()));

        // Selecting a row and pressing Delete unbinds its shortcut directly.
        h.click("shortcut-row:chat.new");
        h.visual_cx.simulate_keystrokes("delete");
        h.park();

        assert_eq!(
            store.read_with(h.visual_cx, |s, _| {
                s.preferences().keybindings.get("chat.new").cloned()
            }),
            Some(None)
        );
    }

    #[gpui::test]
    async fn inactive_settings_panels_skip_theme_locale_and_store_notifications(
        cx: &mut TestAppContext,
    ) {
        let mut h = AppTestHarness::new(cx);
        let store = h.store();
        let dialog = h.view.update(h.visual_cx, |v, cx| v.settings_dialog(cx));

        let (appearance, workspaces, providers, shortcuts, mcp, terminal, sessions) = dialog
            .update(h.visual_cx, |d, cx| {
                (
                    d.appearance_panel_for_test(cx),
                    d.workspaces_panel_for_test(cx),
                    d.providers_panel_for_test(cx),
                    d.shortcuts_panel_for_test(cx),
                    d.mcp_panel_for_test(cx),
                    d.terminal_panel_for_test(cx),
                    d.sessions_panel_for_test(cx),
                )
            });

        let notifications = Rc::new(Cell::new(0usize));

        fn count_notifies<T: 'static>(
            counter: &Rc<Cell<usize>>,
        ) -> impl FnMut(Entity<T>, &mut App) + 'static {
            let counter = Rc::clone(counter);
            move |_, _| {
                counter.set(counter.get() + 1);
            }
        }

        let _subs = h.visual_cx.update(|_window, cx| {
            vec![
                cx.observe(&dialog, count_notifies(&notifications)),
                cx.observe(&appearance, count_notifies(&notifications)),
                cx.observe(&workspaces, count_notifies(&notifications)),
                cx.observe(&providers, count_notifies(&notifications)),
                cx.observe(&shortcuts, count_notifies(&notifications)),
                cx.observe(&mcp, count_notifies(&notifications)),
                cx.observe(&terminal, count_notifies(&notifications)),
                cx.observe(&sessions, count_notifies(&notifications)),
            ]
        });

        store.update(h.visual_cx, |s, cx| {
            s.update_prefs(|p| p.theme = Some(ThemePreference::Light), cx);
            s.toggle_locale(cx);
            s.set_keybinding(SHORTCUT_SPECS[0].id, Some("ctrl-alt-k".to_string()), cx);
        });

        h.park();

        assert_eq!(
            notifications.get(),
            0,
            "closed settings dialog and inactive panels must not notify on theme, locale, or keybinding changes"
        );
    }
}
