//! Keyboard shortcuts settings panel with search, modified/conflict filters, live keystroke
//! recording, unbinding, and per-action or full reset.

use std::collections::HashMap;

use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, Keystroke, OperatingSystem, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_i18n::{ActiveLocale, ResolvedLocale, tr, translate_in_app};
use nmd_storage::preferences::SendShortcut;
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, Kbd, SettingGroup,
    SettingRow, TextInputEvent, TextInputView, UiSize, UiTone, h_between, h_stack, v_stack,
};

use super::ShellOverlayState;
use super::settings_dialog::SettingsSection;
use super::settings_helpers::{
    IndexedFilterCache, enum_segmented_control, observe_settings_section, tokens_match_any,
};
use crate::app_state::AppState;
use crate::shortcuts::{
    ACTION_APP_HIDE, ACTION_APP_HIDE_OTHERS, SHORTCUT_SPECS, ShortcutCategory,
    find_shortcut_conflicts, format_shortcut_for_os, keystroke_to_shortcut_spec,
    resolve_shortcut_for_os, send_shortcut_label, set_global_shortcuts_paused,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ShortcutFilter {
    #[default]
    All,
    Modified,
    Conflicts,
}

struct PreparedShortcutRow {
    spec_index: usize,
    category: ShortcutCategory,
    action_id: &'static str,
    action_id_lower: String,
    label: SharedString,
    label_lower: String,
    has_binding: bool,
    formatted: Option<SharedString>,
    formatted_lower: Option<String>,
    is_modified: bool,
    conflict_badge: Option<SharedString>,
}

type ShortcutsFilterKey = (u64, ResolvedLocale, OperatingSystem, ShortcutFilter);

struct PreparedShortcutsCache {
    settings_revision: u64,
    locale: ResolvedLocale,
    os: OperatingSystem,
    modified_count: usize,
    conflict_count: usize,
    rows: Vec<PreparedShortcutRow>,
}

fn filter_shortcut_rows(
    rows: &[PreparedShortcutRow],
    filter: ShortcutFilter,
    tokens: &[String],
) -> Vec<usize> {
    rows.iter()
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
                        &row.action_id_lower,
                        row.formatted_lower.as_deref().unwrap_or(""),
                    ],
                    tokens,
                )
        })
        .map(|(idx, _)| idx)
        .collect()
}

pub(crate) struct ShortcutsSettingsPanel {
    store: Entity<AppState>,
    search_input: Entity<TextInputView>,
    recorder_focus: FocusHandle,
    filter: ShortcutFilter,
    recording_action: Option<&'static str>,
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
            TextInputView::new(cx)
                .search()
                .placeholder(tr!(cx, "shortcuts.search_placeholder"))
        });

        let search_sub = cx.subscribe(&search_input, |_this, _input, event, cx| {
            if matches!(event, TextInputEvent::Changed(_)) {
                cx.notify();
            }
        });

        let mut subscriptions = observe_settings_section(
            &store,
            &overlays,
            SettingsSection::Shortcuts,
            cx,
            |_, _, _| {},
        );

        // Intercept keystrokes before GPUI's keymap runs so recording an already-bound global
        // shortcut captures the combo instead of triggering the bound action.
        let weak_panel = cx.weak_entity();

        let keystroke_sub = cx.intercept_keystrokes(move |event, _window, cx| {
            let handled = weak_panel
                .update(cx, |panel, cx| {
                    panel.handle_recorded_keystroke(&event.keystroke, cx)
                })
                .unwrap_or(false);

            if handled {
                cx.stop_propagation();
            }
        });

        let release_sub = cx.on_release(|this, cx| {
            if this.recording_action.take().is_some() {
                set_global_shortcuts_paused(false, cx);
            }
        });

        subscriptions.extend([search_sub, keystroke_sub, release_sub]);

        Self {
            store,
            search_input,
            recorder_focus: cx.focus_handle(),
            filter: ShortcutFilter::All,
            recording_action: None,
            prepared_cache: None,
            visible_cache: IndexedFilterCache::default(),
            blur_sub: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.stop_recording(cx);
    }

    pub fn has_active_submodal(&self) -> bool {
        self.recording_action.is_some()
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        self.stop_recording(cx)
    }

    #[cfg(test)]
    pub(crate) fn recording_action_for_test(&self) -> Option<&'static str> {
        self.recording_action
    }

    fn begin_recording(
        &mut self,
        action_id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.recording_action = Some(action_id);
        set_global_shortcuts_paused(true, cx);

        if self.blur_sub.is_none() {
            self.blur_sub = Some(
                cx.on_blur(&self.recorder_focus, window, |this, _window, cx| {
                    this.stop_recording(cx);
                }),
            );
        }

        window.focus(&self.recorder_focus, cx);
        cx.notify();
    }

    fn stop_recording(&mut self, cx: &mut Context<Self>) -> bool {
        if self.recording_action.take().is_some() {
            set_global_shortcuts_paused(false, cx);
            cx.notify();
            return true;
        }

        false
    }

    fn handle_recorded_keystroke(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(action_id) = self.recording_action else {
            return false;
        };

        let key = keystroke.key.as_str();
        let no_mods = !keystroke.modifiers.platform
            && !keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.shift;

        if key == "escape" && no_mods {
            self.stop_recording(cx);
            return true;
        }

        if matches!(key, "backspace" | "delete") && no_mods {
            self.stop_recording(cx);
            self.store.update(cx, |store, cx| {
                store.set_keybinding(action_id, None, cx);
            });
            return true;
        }

        let os = cx.platform_info().os;

        if let Some(spec) = keystroke_to_shortcut_spec(keystroke, os) {
            self.stop_recording(cx);
            self.store.update(cx, |store, cx| {
                store.set_keybinding(action_id, Some(spec), cx);
            });
        }

        true
    }

    fn ensure_prepared_cache(&mut self, os: OperatingSystem, cx: &App) -> ShortcutsFilterKey {
        let settings_revision = self.store.read(cx).settings_revision();
        let locale = cx.ui_locale();
        let filter_key = (settings_revision, locale, os, self.filter);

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
            let resolved_spec = resolve_shortcut_for_os(spec.id, overrides, os);
            let has_binding = resolved_spec.is_some();
            let formatted_string = resolved_spec
                .as_deref()
                .and_then(|s| format_shortcut_for_os(s, os));
            let formatted_lower = formatted_string.as_deref().map(str::to_ascii_lowercase);
            let formatted = formatted_string.map(SharedString::from);
            let is_modified = overrides.contains_key(spec.id);

            let conflict_badge = conflicts.get(spec.id).map(|peers| {
                let peer_names: Vec<&str> = peers
                    .iter()
                    .filter_map(|peer_id| labels_by_id.get(peer_id).map(SharedString::as_ref))
                    .collect();
                tr!(cx, "shortcuts.conflict_with", other = peer_names.join(", "))
            });

            rows.push(PreparedShortcutRow {
                spec_index,
                category: spec.category,
                action_id: spec.id,
                action_id_lower: spec.id.to_ascii_lowercase(),
                label_lower: label.to_ascii_lowercase(),
                label,
                has_binding,
                formatted,
                formatted_lower,
                is_modified,
                conflict_badge,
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

        self.visible_cache
            .get_or_compute(key, &raw_query, |tokens| {
                (filter_shortcut_rows(rows, filter, tokens), ())
            })
            .0
    }

    fn handle_recorder_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.handle_recorded_keystroke(&event.keystroke, cx) {
            cx.stop_propagation();
        }
    }
}

impl Render for ShortcutsSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let os = cx.platform_info().os;
        let filter_key = self.ensure_prepared_cache(os, cx);
        let send_shortcut = self.store.read(cx).preferences().send_shortcut;
        let send_mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);
        let store_send = self.store.clone();
        let store_reset_all = self.store.clone();
        let entity_send = cx.entity().downgrade();
        let entity_filter = cx.entity().downgrade();

        let (modified_count, conflict_count) = self
            .prepared_cache
            .as_ref()
            .map_or((0, 0), |cache| (cache.modified_count, cache.conflict_count));

        let send_group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "settings.send_message")).control(enum_segmented_control(
                "shortcuts-send-key",
                &[
                    (SendShortcut::Enter, SharedString::new_static("Enter")),
                    (SendShortcut::ModEnter, send_mod_label),
                ],
                send_shortcut,
                move |next, _window, cx| {
                    let _ = entity_send.update(cx, |this, cx| {
                        this.stop_recording(cx);
                    });
                    store_send.update(cx, |store, cx| {
                        store.update_prefs(|p| p.send_shortcut = Some(next), cx);
                    });
                },
            )),
        );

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

        let toolbar = h_between()
            .flex_wrap()
            .gap(px(10.0))
            .child(
                div()
                    .w(px(220.0))
                    .capture_any_mouse_down(cx.listener(|this, _event, _window, cx| {
                        this.stop_recording(cx);
                    }))
                    .child(self.search_input.clone()),
            )
            .child(
                h_stack(8.0)
                    .child(enum_segmented_control(
                        "shortcuts-filter",
                        &[
                            (ShortcutFilter::All, tr!(cx, "shortcuts.filter_all")),
                            (ShortcutFilter::Modified, modified_tab_label),
                            (ShortcutFilter::Conflicts, conflict_tab_label),
                        ],
                        self.filter,
                        move |next, _window, cx| {
                            let _ = entity_filter.update(cx, |this, cx| {
                                this.stop_recording(cx);

                                if this.filter != next {
                                    this.filter = next;
                                    cx.notify();
                                }
                            });
                        },
                    ))
                    .child(
                        Button::new("shortcuts-reset-all", tr!(cx, "shortcuts.reset_all"))
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::RotateCcw)
                            .disabled(modified_count == 0)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.stop_recording(cx);
                                store_reset_all.update(cx, |store, cx| {
                                    store.reset_all_keybindings(cx);
                                });
                            })),
                    ),
            );

        let mut root = v_stack(16.0)
            .id("shortcuts-settings-panel")
            .track_focus(&self.recorder_focus)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_recorder_key_down(event, window, cx);
            }))
            .child(send_group)
            .child(toolbar);

        if self.recording_action.is_some() {
            root = root.child(
                h_stack(8.0)
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.accent_border)
                    .bg(theme.accent_soft)
                    .text_size(px(12.5))
                    .text_color(theme.accent_fg)
                    .child(
                        Icon::new(IconName::Keyboard)
                            .size(px(14.0))
                            .color(theme.accent),
                    )
                    .child(tr!(cx, "shortcuts.recording_hint")),
            );
        }

        let mut any_visible = false;
        let raw_query = self.search_input.read(cx).text().to_string();

        if let Some(cache) = &self.prepared_cache {
            let filter = self.filter;

            let (visible_indices, ()) =
                self.visible_cache
                    .get_or_compute(filter_key, &raw_query, |tokens| {
                        (filter_shortcut_rows(&cache.rows, filter, tokens), ())
                    });

            for category in ShortcutCategory::ALL {
                let mut group =
                    SettingGroup::new().title(translate_in_app(cx, category.label_key()));
                let mut category_rows = 0usize;

                for &row_idx in visible_indices {
                    let row = &cache.rows[row_idx];

                    if row.category != category {
                        continue;
                    }

                    category_rows += 1;
                    any_visible = true;
                    let spec_index = row.spec_index;
                    let action_id = row.action_id;
                    let is_recording = self.recording_action == Some(action_id);

                    let mut title_line = h_stack(6.0).child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(row.label.clone()),
                    );

                    if row.is_modified {
                        title_line = title_line.child(
                            Badge::new(tr!(cx, "shortcuts.modified_badge")).tone(UiTone::Accent),
                        );
                    }

                    if let Some(conflict_text) = &row.conflict_badge {
                        title_line =
                            title_line.child(Badge::new(conflict_text.clone()).tone(UiTone::Warn));
                    }

                    let record_pill: AnyElement = if is_recording {
                        div()
                            .id(("shortcut-record-btn", spec_index))
                            .debug_selector(move || format!("shortcut-record:{action_id}"))
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.accent)
                            .bg(theme.accent_soft)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.accent_fg)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.stop_recording(cx);
                            }))
                            .child(tr!(cx, "shortcuts.press_keys"))
                            .into_any_element()
                    } else {
                        let key_visual: AnyElement = if let Some(display) = &row.formatted {
                            Kbd::new(display.clone()).into_any_element()
                        } else {
                            Badge::new(tr!(cx, "shortcuts.unbound"))
                                .tone(UiTone::Neutral)
                                .into_any_element()
                        };

                        let hover_bg = theme.bg_control_hover;

                        div()
                            .id(("shortcut-record-btn", spec_index))
                            .debug_selector(move || format!("shortcut-record:{action_id}"))
                            .flex()
                            .items_center()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(theme.border_subtle)
                            .bg(theme.bg_frame)
                            .hover(move |s| s.bg(hover_bg))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _event, window, cx| {
                                this.begin_recording(action_id, window, cx);
                            }))
                            .child(key_visual)
                            .into_any_element()
                    };

                    let mut controls = h_stack(4.0).flex_shrink_0().child(record_pill);

                    if row.has_binding {
                        let store_unbind = self.store.clone();

                        controls = controls.child(
                            IconButton::new(("shortcut-unbind", spec_index), IconName::X)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.stop_recording(cx);
                                    store_unbind.update(cx, |store, cx| {
                                        store.set_keybinding(action_id, None, cx);
                                    });
                                })),
                        );
                    }

                    if row.is_modified {
                        let store_reset = self.store.clone();

                        controls = controls.child(
                            IconButton::new(("shortcut-reset", spec_index), IconName::RotateCcw)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    this.stop_recording(cx);
                                    store_reset.update(cx, |store, cx| {
                                        store.reset_keybinding(action_id, cx);
                                    });
                                })),
                        );
                    }

                    group = group.row(
                        h_between()
                            .gap(px(12.0))
                            .px(px(16.0))
                            .py(px(10.0))
                            .child(
                                v_stack(2.0).min_w_0().child(title_line).child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.fg_muted)
                                        .child(action_id),
                                ),
                            )
                            .child(controls),
                    );
                }

                if category_rows > 0 {
                    root = root.child(group);
                }
            }
        }

        if !any_visible {
            root = root.child(
                div()
                    .py(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "shortcuts.empty_filter")),
            );
        }

        root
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
    use tempfile::TempDir;

    use super::*;
    use crate::app_runtime::AppRuntime;
    use crate::views::test_support::{init_test_app, mount_main_view};

    #[gpui::test]
    async fn prepared_shortcuts_cache_reuses_rows_across_search_and_updates_on_conflict(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let dialog = view.update(cx, |v, cx| v.settings_dialog(cx));
        let panel = dialog.update(cx, |d, cx| d.shortcuts_panel_for_test(cx));

        let (rows_ptr, total_visible) = panel.update(cx, |p, cx| {
            let os = cx.platform_info().os;
            let total = p.ensure_visible_indices(os, cx).len();
            let cache = p.prepared_cache.as_ref().unwrap();
            assert_eq!(cache.conflict_count, 0);
            (cache.rows.as_ptr(), total)
        });

        // Search and filter changes reuse the prepared row buffer without recomputing conflicts.
        panel.update(cx, |p, cx| {
            let os = cx.platform_info().os;
            let search = p.search_input.clone();
            search.update(cx, |input, cx| input.set_value("settings", cx));

            let visible_len = p.ensure_visible_indices(os, cx).len();
            let cache = p.prepared_cache.as_ref().unwrap();
            assert_eq!(cache.rows.as_ptr(), rows_ptr);
            assert!(visible_len < total_visible);
            assert!(visible_len > 0);
        });

        // Creating a keybinding conflict bumps settings_revision and refreshes conflict badges.
        let store = view.read_with(cx, |v, _| v.store.clone());

        let first_id = SHORTCUT_SPECS[0].id;
        let second_id = SHORTCUT_SPECS[1].id;
        store.update(cx, |s, cx| {
            s.set_keybinding(first_id, Some("ctrl-alt-k".to_string()), cx);
            s.set_keybinding(second_id, Some("ctrl-alt-k".to_string()), cx);
        });

        panel.update(cx, |p, cx| {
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
    async fn inactive_settings_panels_skip_theme_locale_and_store_notifications(
        cx: &mut TestAppContext,
    ) {
        init_test_app(cx);
        let dir = TempDir::new().unwrap();
        let runtime = AppRuntime::open_in_memory(dir.path()).unwrap();
        let (view, cx) = mount_main_view(runtime, cx);

        let store = view.read_with(cx, |v, _| v.store.clone());
        let dialog = view.update(cx, |v, cx| v.settings_dialog(cx));

        let (appearance, workspaces, providers, shortcuts, mcp, terminal, sessions) = dialog
            .update(cx, |d, cx| {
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

        let _subs = cx.update(|_window, cx| {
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

        store.update(cx, |s, cx| {
            s.update_prefs(|p| p.theme = Some(ThemePreference::Light), cx);
            s.toggle_locale(cx);
            s.set_keybinding(SHORTCUT_SPECS[0].id, Some("ctrl-alt-k".to_string()), cx);
        });

        cx.run_until_parked();

        assert_eq!(
            notifications.get(),
            0,
            "closed settings dialog and inactive panels must not notify on theme, locale, or keybinding changes"
        );
    }
}
