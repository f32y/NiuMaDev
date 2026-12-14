//! Keyboard shortcuts settings panel with search, modified/conflict filters, live keystroke
//! recording, unbinding, and per-action or full reset.

use gpui::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, Keystroke, OperatingSystem, ParentElement,
    Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_i18n::{UiLocale, tr, translate_in_app};
use nmd_storage::preferences::SendShortcut;
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, Icon, IconButton, IconName, Kbd, SegmentOption,
    SegmentedControl, SettingGroup, SettingRow, TextInputEvent, TextInputView, Theme, UiSize,
    UiTone,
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

pub(crate) struct ShortcutsSettingsPanel {
    store: Entity<AppState>,
    search_input: Entity<TextInputView>,
    recorder_focus: FocusHandle,
    filter: ShortcutFilter,
    recording_action: Option<&'static str>,
    blur_sub: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for ShortcutsSettingsPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.recorder_focus.clone()
    }
}

impl ShortcutsSettingsPanel {
    pub fn new(store: Entity<AppState>, cx: &mut Context<Self>) -> Self {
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

        let mut last_keybindings = store.read(cx).preferences().keybindings.clone();
        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |_this, store, cx| {
            let store_ref = store.read(cx);
            let data_rev = store_ref.settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            let next = &store_ref.preferences().keybindings;

            if *next != last_keybindings {
                last_keybindings = next.clone();

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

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

        Self {
            store,
            search_input,
            recorder_focus: cx.focus_handle(),
            filter: ShortcutFilter::All,
            recording_action: None,
            blur_sub: None,
            _subscriptions: vec![
                search_sub,
                store_sub,
                theme_sub,
                locale_sub,
                keystroke_sub,
                release_sub,
            ],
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

        let (send_shortcut, overrides) = {
            let prefs = self.store.read(cx).preferences();

            (prefs.send_shortcut, prefs.keybindings.clone())
        };

        let send_index = match send_shortcut {
            SendShortcut::Enter => 0,
            SendShortcut::ModEnter => 1,
        };

        let send_mod_label = send_shortcut_label(SendShortcut::ModEnter, cx);
        let store_send = self.store.clone();
        let store_reset_all = self.store.clone();

        let conflicts = find_shortcut_conflicts(&overrides, os);
        let modified_count = overrides.len();
        let conflict_count = conflicts.len();

        let query = self
            .search_input
            .read(cx)
            .text()
            .trim()
            .to_ascii_lowercase();

        let filter_index = match self.filter {
            ShortcutFilter::All => 0,
            ShortcutFilter::Modified => 1,
            ShortcutFilter::Conflicts => 2,
        };

        let send_group = SettingGroup::new().row(
            SettingRow::new(tr!(cx, "settings.send_message")).control(
                SegmentedControl::new(
                    "shortcuts-send-key",
                    vec![
                        SegmentOption::text("Enter"),
                        SegmentOption::text(send_mod_label),
                    ],
                    send_index,
                )
                .on_select(cx.listener(
                    move |this, &index: &usize, _window, cx| {
                        this.stop_recording(cx);

                        store_send.update(cx, |store, cx| {
                            let next = if index == 1 {
                                SendShortcut::ModEnter
                            } else {
                                SendShortcut::Enter
                            };

                            store.set_send_shortcut(next, cx);
                        });
                    },
                )),
            ),
        );

        let modified_tab_label = if modified_count > 0 {
            SharedString::from(format!(
                "{} ({modified_count})",
                tr!(cx, "shortcuts.filter_modified")
            ))
        } else {
            tr!(cx, "shortcuts.filter_modified")
        };

        let conflict_tab_label = if conflict_count > 0 {
            SharedString::from(format!(
                "{} ({conflict_count})",
                tr!(cx, "shortcuts.filter_conflicts")
            ))
        } else {
            tr!(cx, "shortcuts.filter_conflicts")
        };

        let toolbar = div()
            .flex()
            .items_center()
            .justify_between()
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
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        SegmentedControl::new(
                            "shortcuts-filter",
                            vec![
                                SegmentOption::text(tr!(cx, "shortcuts.filter_all")),
                                SegmentOption::text(modified_tab_label),
                                SegmentOption::text(conflict_tab_label),
                            ],
                            filter_index,
                        )
                        .on_select(cx.listener(
                            |this, &index: &usize, _window, cx| {
                                this.stop_recording(cx);

                                this.filter = match index {
                                    1 => ShortcutFilter::Modified,
                                    2 => ShortcutFilter::Conflicts,
                                    _ => ShortcutFilter::All,
                                };

                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        Button::new("shortcuts-reset-all", tr!(cx, "shortcuts.reset_all"))
                            .size(UiSize::Xs)
                            .secondary()
                            .icon(IconName::RotateCcw)
                            .disabled(overrides.is_empty())
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.stop_recording(cx);

                                store_reset_all.update(cx, |store, cx| {
                                    store.reset_all_keybindings(cx);
                                });
                            })),
                    ),
            );

        let mut root = div()
            .id("shortcuts-settings-panel")
            .track_focus(&self.recorder_focus)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_recorder_key_down(event, window, cx);
            }))
            .flex()
            .flex_col()
            .gap(px(16.0))
            .child(send_group)
            .child(toolbar);

        if self.recording_action.is_some() {
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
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

        for category in ShortcutCategory::ALL {
            let mut group = SettingGroup::new().title(translate_in_app(cx, category.label_key()));
            let mut category_rows = 0usize;

            for (spec_index, spec) in SHORTCUT_SPECS.iter().enumerate() {
                if spec.category != category || !is_action_supported_on_os(spec.id, os) {
                    continue;
                }

                let is_modified = overrides.contains_key(spec.id);
                let conflict_peers = conflicts.get(spec.id);
                let has_conflict = conflict_peers.is_some();

                match self.filter {
                    ShortcutFilter::All => {}
                    ShortcutFilter::Modified if !is_modified => continue,
                    ShortcutFilter::Conflicts if !has_conflict => continue,
                    _ => {}
                }

                let label = translate_in_app(cx, spec.label_key);
                let resolved_spec = resolve_shortcut_for_os(spec.id, &overrides, os);

                let formatted = resolved_spec
                    .as_deref()
                    .and_then(|s| format_shortcut_for_os(s, os));

                if !query.is_empty() {
                    let matches_label = label.to_ascii_lowercase().contains(&query);
                    let matches_id = spec.id.to_ascii_lowercase().contains(&query);

                    let matches_key = formatted
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&query));

                    if !matches_label && !matches_id && !matches_key {
                        continue;
                    }
                }

                category_rows += 1;
                any_visible = true;

                let action_id = spec.id;
                let is_recording = self.recording_action == Some(action_id);

                let mut title_line = div().flex().items_center().gap(px(6.0)).child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(label),
                );

                if is_modified {
                    title_line = title_line.child(
                        Badge::new(tr!(cx, "shortcuts.modified_badge")).tone(UiTone::Accent),
                    );
                }

                if let Some(peers) = conflict_peers {
                    let peer_names: Vec<String> = peers
                        .iter()
                        .filter_map(|peer_id| {
                            SHORTCUT_SPECS
                                .iter()
                                .find(|entry| entry.id == *peer_id)
                                .map(|entry| translate_in_app(cx, entry.label_key).to_string())
                        })
                        .collect();

                    let conflict_text =
                        tr!(cx, "shortcuts.conflict_with", other = peer_names.join(", "));

                    title_line = title_line.child(Badge::new(conflict_text).tone(UiTone::Warn));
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
                    let key_visual: AnyElement = if let Some(display) = formatted {
                        Kbd::new(display).into_any_element()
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

                let mut controls = div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
                    .child(record_pill);

                if resolved_spec.is_some() {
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

                if is_modified {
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
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .px(px(16.0))
                        .py(px(10.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .min_w_0()
                                .child(title_line)
                                .child(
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
