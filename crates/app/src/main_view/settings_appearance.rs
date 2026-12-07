//! Appearance settings panel covering independent light/dark themes, custom JSON theme management,
//! accent color presets and custom hex, syntax/diff palettes, typography, chat width, and status bar order.

use std::fs;

use gpui::{
    AnyElement, AppContext, ClipboardItem, Context, Entity, FileDialogFilter, FocusHandle,
    Focusable, FontWeight, Hsla, InteractiveElement, IntoElement, KeyDownEvent, ParentElement,
    PathPromptOptions, Render, SharedString, Styled, Subscription, Window, div, px,
};
use nmt_chat_ui::CURATED_CODE_THEMES;
use nmt_protocol::id::ThemeId;
use nmt_protocol::state::{
    CHAT_FONT_SIZE_DEFAULT, CHAT_FONT_SIZE_MAX, CHAT_FONT_SIZE_MIN, CHAT_FONT_SIZE_STEP,
    ChatWidthPreference, FontAntialiasing, LocalePreference, StatusBarItemId, ThemePreference,
    clamp_chat_font_size, normalize_status_bar_items,
};
use nmt_protocol::theme::{
    CustomThemeFile, DiffPalettePreference, ThemeAppearance, builtin_themes,
};
use nmt_ui::i18n::translate_in_app;
use nmt_ui::{
    ActiveLocale, ActiveTheme, Button, Disableable, FontSelect, FontSelectEvent, FontSelectPreset,
    Icon, IconButton, IconName, OVERLAY_PRIORITY_DIALOG, SegmentOption, SegmentedControl, Select,
    SelectAlign, SelectOption, SettingGroup, SettingRow, TextAreaView, TextInputEvent,
    TextInputView, Theme, ThemeContrast, ToastTone, ToggleSwitch, UiLocale, UiSize,
    ensure_system_fonts_loaded, parse_css_color, tr, ui_font_display_name,
};

use super::ShellOverlayState;
use crate::app_store::AppStore;

const APPEARANCE_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 5;

const ACCENT_PRESETS: &[(&str, &str)] = &[
    ("#2F75C3", "settings.accent_cobalt"),
    ("#10B981", "settings.accent_emerald"),
    ("#8B5CF6", "settings.accent_violet"),
    ("#F59E0B", "settings.accent_amber"),
    ("#F43F5E", "settings.accent_rose"),
    ("#06B6D4", "settings.accent_cyan"),
];

const CUSTOM_THEME_TEMPLATE: &str = r##"{
  "version": 1,
  "id": "my-custom-theme",
  "name": "My Custom Theme",
  "author": "You",
  "variants": {
    "light": {
      "colors": {
        "bgApp": "#F7F8FA",
        "bgSidebar": "#F0F2F5",
        "bgPanel": "#FFFFFF",
        "fgPrimary": "#111318",
        "accent": "#2F75C3"
      }
    },
    "dark": {
      "colors": {
        "bgApp": "#111318",
        "bgSidebar": "#0B0D11",
        "bgPanel": "#181B22",
        "fgPrimary": "#F3F4F6",
        "accent": "#4F8EF7"
      }
    }
  }
}
"##;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenAppearanceSelect {
    LightTheme,
    DarkTheme,
    AccentColor,
    CodeTheme,
    DiffPalette,
}

pub(crate) struct AppearanceSettingsPanel {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    focus_handle: FocusHandle,
    open_select: Option<OpenAppearanceSelect>,
    custom_accent_open: bool,
    accent_hex_input: Entity<TextInputView>,
    font_size_input: Entity<TextInputView>,
    font_size_blur_sub: Option<Subscription>,
    pending_restore_focus: bool,
    ui_font_select: Entity<FontSelect>,
    mono_font_select: Entity<FontSelect>,
    font_select: Entity<FontSelect>,
    ui_font_preview_override: Option<Option<SharedString>>,
    mono_font_preview_override: Option<Option<SharedString>>,
    font_preview_override: Option<Option<SharedString>>,
    theme_json_open: bool,
    theme_json_input: Entity<TextAreaView>,
    theme_json_error: Option<SharedString>,
    last_synced_accent: Option<String>,
    last_synced_font_size: f32,
    _subscriptions: Vec<Subscription>,
}

impl AppearanceSettingsPanel {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            initial_accent,
            initial_ui_font,
            initial_mono_font,
            initial_font,
            initial_font_size,
            default_ui_label,
            default_mono_label,
        ) = {
            let store_ref = store.read(cx);
            let prefs = store_ref.preferences();

            (
                prefs.accent_color.clone(),
                prefs.ui_font_family.clone(),
                prefs.mono_font_family.clone(),
                prefs.chat_font_family.clone(),
                prefs.font_size,
                ui_font_display_name(store_ref.default_ui_font_family().as_ref()),
                store_ref.default_mono_font_family().clone(),
            )
        };

        let accent_hex_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder("#2F75C3")
                .value(initial_accent.as_deref().unwrap_or(""))
        });

        let font_size_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .height(UiSize::Sm.height())
                .suffix("px")
                .placeholder(format_chat_font_size(CHAT_FONT_SIZE_DEFAULT))
                .value(format_chat_font_size(initial_font_size))
        });

        let ui_font_select = cx.new(|cx| {
            FontSelect::new(
                "settings-ui-font-family-select",
                initial_ui_font.map(SharedString::from),
                cx,
            )
            .preset(FontSelectPreset::Ui)
            .default_font_name(default_ui_label)
            .align(SelectAlign::Right)
            .min_width(px(176.0))
            .menu_width(px(284.0))
            .priority(APPEARANCE_SELECT_PRIORITY)
        });

        let mono_font_select = cx.new(|cx| {
            FontSelect::new(
                "settings-mono-font-family-select",
                initial_mono_font.map(SharedString::from),
                cx,
            )
            .preset(FontSelectPreset::Monospace)
            .default_font_name(default_mono_label)
            .align(SelectAlign::Right)
            .min_width(px(176.0))
            .menu_width(px(284.0))
            .priority(APPEARANCE_SELECT_PRIORITY)
        });

        let font_select = cx.new(|cx| {
            FontSelect::new(
                "settings-font-family-select",
                initial_font.map(SharedString::from),
                cx,
            )
            .align(SelectAlign::Right)
            .min_width(px(176.0))
            .menu_width(px(284.0))
            .priority(APPEARANCE_SELECT_PRIORITY)
        });

        let theme_json_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(6)
                .max_lines(12)
                .placeholder(tr!(cx, "settings.custom_theme_json_placeholder"))
        });

        let store_sub = cx.observe(&store, |this, store, cx| {
            let (accent, ui_font, mono_font, font, font_size) = {
                let prefs = store.read(cx).preferences();

                (
                    prefs.accent_color.clone(),
                    prefs.ui_font_family.clone(),
                    prefs.mono_font_family.clone(),
                    prefs.chat_font_family.clone(),
                    prefs.font_size,
                )
            };

            if this.last_synced_accent != accent {
                this.last_synced_accent = accent.clone();

                this.accent_hex_input.update(cx, |input, cx| {
                    input.set_value(accent.as_deref().unwrap_or(""), cx);
                });
            }

            if (this.last_synced_font_size - font_size).abs() >= f32::EPSILON {
                this.last_synced_font_size = font_size;

                let expected = format_chat_font_size(font_size);

                if this.font_size_input.read(cx).text().trim() != expected {
                    this.font_size_input.update(cx, |input, cx| {
                        input.set_value(&expected, cx);
                    });
                }
            }

            let target_ui_font = ui_font.map(SharedString::from);

            this.ui_font_select.update(cx, |picker, cx| {
                picker.set_selected(target_ui_font, cx);
            });

            let target_mono_font = mono_font.map(SharedString::from);

            this.mono_font_select.update(cx, |picker, cx| {
                picker.set_selected(target_mono_font, cx);
            });

            let target_font = font.map(SharedString::from);

            this.font_select.update(cx, |picker, cx| {
                picker.set_selected(target_font, cx);
            });

            cx.notify();
        });

        let accent_sub = cx.subscribe(&accent_hex_input, |this, _input, event, cx| match event {
            TextInputEvent::Submit(_) => this.apply_custom_accent(cx),
            TextInputEvent::Escape => {
                this.custom_accent_open = false;

                cx.notify();
            }
            TextInputEvent::Changed(_) => {
                cx.notify();
            }
        });

        let font_size_sub = cx.subscribe(&font_size_input, |this, _input, event, cx| match event {
            TextInputEvent::Changed(value) => {
                if let Some(size) = parse_live_font_size_input(value) {
                    this.last_synced_font_size = size;

                    this.store.update(cx, |store, cx| {
                        store.set_chat_font_size(size, cx);
                    });
                }
            }
            TextInputEvent::Submit(_) => {
                this.commit_font_size_input(cx);
            }
            TextInputEvent::Escape => {
                this.revert_font_size_input(cx);

                this.pending_restore_focus = true;

                cx.notify();
            }
        });

        let ui_font_sub = cx.subscribe(
            &ui_font_select,
            |this, _picker, event: &FontSelectEvent, cx| match event {
                FontSelectEvent::Select(family) => {
                    this.ui_font_preview_override = None;

                    this.store.update(cx, |store, cx| {
                        store.set_ui_font_family(family.as_deref(), cx);
                    });
                }
                FontSelectEvent::PreviewChanged(preview) => {
                    if this.ui_font_preview_override != *preview {
                        this.ui_font_preview_override = preview.clone();

                        cx.notify();
                    }
                }
                FontSelectEvent::OpenChanged(open) => {
                    if *open {
                        this.open_select = None;

                        this.mono_font_select
                            .update(cx, |picker, cx| picker.close(cx));

                        this.font_select.update(cx, |picker, cx| picker.close(cx));

                        cx.notify();
                    }
                }
            },
        );

        let mono_font_sub = cx.subscribe(
            &mono_font_select,
            |this, _picker, event: &FontSelectEvent, cx| match event {
                FontSelectEvent::Select(family) => {
                    this.mono_font_preview_override = None;

                    this.store.update(cx, |store, cx| {
                        store.set_mono_font_family(family.as_deref(), cx);
                    });
                }
                FontSelectEvent::PreviewChanged(preview) => {
                    if this.mono_font_preview_override != *preview {
                        this.mono_font_preview_override = preview.clone();

                        cx.notify();
                    }
                }
                FontSelectEvent::OpenChanged(open) => {
                    if *open {
                        this.open_select = None;

                        this.ui_font_select
                            .update(cx, |picker, cx| picker.close(cx));

                        this.font_select.update(cx, |picker, cx| picker.close(cx));

                        cx.notify();
                    }
                }
            },
        );

        let font_sub = cx.subscribe(
            &font_select,
            |this, _picker, event: &FontSelectEvent, cx| match event {
                FontSelectEvent::Select(family) => {
                    this.font_preview_override = None;

                    this.store.update(cx, |store, cx| {
                        store.set_chat_font_family(family.as_deref(), cx);
                    });
                }
                FontSelectEvent::PreviewChanged(preview) => {
                    if this.font_preview_override != *preview {
                        this.font_preview_override = preview.clone();

                        cx.notify();
                    }
                }
                FontSelectEvent::OpenChanged(open) => {
                    if *open {
                        this.open_select = None;

                        this.ui_font_select
                            .update(cx, |picker, cx| picker.close(cx));

                        this.mono_font_select
                            .update(cx, |picker, cx| picker.close(cx));

                        cx.notify();
                    }
                }
            },
        );

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            overlays,
            focus_handle: cx.focus_handle(),
            open_select: None,
            custom_accent_open: false,
            accent_hex_input,
            font_size_input,
            font_size_blur_sub: None,
            pending_restore_focus: false,
            ui_font_select,
            mono_font_select,
            font_select,
            ui_font_preview_override: None,
            mono_font_preview_override: None,
            font_preview_override: None,
            theme_json_open: false,
            theme_json_input,
            theme_json_error: None,
            last_synced_accent: initial_accent,
            last_synced_font_size: initial_font_size,
            _subscriptions: vec![
                store_sub,
                accent_sub,
                font_size_sub,
                ui_font_sub,
                mono_font_sub,
                font_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        ensure_system_fonts_loaded(cx, false);
    }

    #[cfg(test)]
    pub(crate) fn ui_font_select_for_test(&self) -> &Entity<FontSelect> {
        &self.ui_font_select
    }

    #[cfg(test)]
    pub(crate) fn mono_font_select_for_test(&self) -> &Entity<FontSelect> {
        &self.mono_font_select
    }

    #[cfg(test)]
    pub(crate) fn font_select_for_test(&self) -> &Entity<FontSelect> {
        &self.font_select
    }

    #[cfg(test)]
    pub(crate) fn font_size_input_for_test(&self) -> &Entity<TextInputView> {
        &self.font_size_input
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.commit_font_size_input(cx);

        self.ui_font_select
            .update(cx, |picker, cx| picker.close_immediately(cx));

        self.mono_font_select
            .update(cx, |picker, cx| picker.close_immediately(cx));

        self.font_select
            .update(cx, |picker, cx| picker.close_immediately(cx));

        let had_preview = self.ui_font_preview_override.take().is_some()
            || self.mono_font_preview_override.take().is_some()
            || self.font_preview_override.take().is_some();

        if self.open_select.is_some()
            || self.custom_accent_open
            || self.theme_json_open
            || had_preview
        {
            self.open_select = None;
            self.custom_accent_open = false;
            self.theme_json_open = false;
            self.theme_json_error = None;

            cx.notify();
        }
    }

    pub fn has_active_submodal(&self, cx: &Context<Self>) -> bool {
        self.open_select.is_some()
            || self.ui_font_select.read(cx).is_open()
            || self.mono_font_select.read(cx).is_open()
            || self.font_select.read(cx).is_open()
            || self.custom_accent_open
            || self.theme_json_open
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.ui_font_select.read(cx).is_open() {
            self.ui_font_select
                .update(cx, |picker, cx| picker.close(cx));

            self.ui_font_preview_override = None;

            cx.notify();

            return true;
        }

        if self.mono_font_select.read(cx).is_open() {
            self.mono_font_select
                .update(cx, |picker, cx| picker.close(cx));

            self.mono_font_preview_override = None;

            cx.notify();

            return true;
        }

        if self.font_select.read(cx).is_open() {
            self.font_select.update(cx, |picker, cx| picker.close(cx));

            self.font_preview_override = None;

            cx.notify();

            return true;
        }

        if self.open_select.take().is_some() {
            cx.notify();

            return true;
        }

        if self.custom_accent_open {
            self.custom_accent_open = false;

            cx.notify();

            return true;
        }

        if self.theme_json_open {
            self.theme_json_open = false;
            self.theme_json_error = None;

            cx.notify();

            return true;
        }

        false
    }

    fn set_open_select(&mut self, target: Option<OpenAppearanceSelect>, cx: &mut Context<Self>) {
        if target.is_some() {
            self.ui_font_select
                .update(cx, |picker, cx| picker.close(cx));

            self.mono_font_select
                .update(cx, |picker, cx| picker.close(cx));

            self.font_select.update(cx, |picker, cx| picker.close(cx));
        }

        self.open_select = target;

        cx.notify();
    }

    fn commit_font_size_input(&mut self, cx: &mut Context<Self>) {
        let raw = self.font_size_input.read(cx).text().to_string();
        let current = self.store.read(cx).preferences().font_size;
        let target = parse_clamped_font_size_input(&raw).unwrap_or(current);

        self.last_synced_font_size = target;

        let normalized = format_chat_font_size(target);

        if self.font_size_input.read(cx).text() != normalized {
            self.font_size_input.update(cx, |input, cx| {
                input.set_value(&normalized, cx);
            });
        }

        if (target - current).abs() >= f32::EPSILON {
            self.store.update(cx, |store, cx| {
                store.set_chat_font_size(target, cx);
            });
        }
    }

    fn revert_font_size_input(&mut self, cx: &mut Context<Self>) {
        let current = self.store.read(cx).preferences().font_size;

        self.last_synced_font_size = current;

        let text = format_chat_font_size(current);

        if self.font_size_input.read(cx).text() != text {
            self.font_size_input.update(cx, |input, cx| {
                input.set_value(&text, cx);
            });
        }
    }

    fn step_chat_font_size(&mut self, steps: i32, cx: &mut Context<Self>) {
        let current = self.store.read(cx).preferences().font_size;

        let next = clamp_chat_font_size(
            f64::from(current) + f64::from(steps) * f64::from(CHAT_FONT_SIZE_STEP),
        );

        self.last_synced_font_size = next;

        let normalized = format_chat_font_size(next);

        self.font_size_input.update(cx, |input, cx| {
            input.set_value(&normalized, cx);
        });

        self.store.update(cx, |store, cx| {
            store.set_chat_font_size(next, cx);
        });
    }

    fn apply_custom_accent(&mut self, cx: &mut Context<Self>) {
        let raw = self.accent_hex_input.read(cx).text().trim().to_string();

        if raw.is_empty() {
            self.custom_accent_open = false;

            self.store.update(cx, |store, cx| {
                store.set_accent_color(None, cx);
            });

            cx.notify();

            return;
        }

        let normalized = if raw.starts_with('#') {
            raw
        } else {
            format!("#{raw}")
        };

        if parse_css_color(&normalized).is_none() {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Warning,
                    tr!(cx, "settings.accent_invalid_title"),
                    Some(SharedString::from(normalized)),
                    cx,
                );
            });

            return;
        }

        self.custom_accent_open = false;

        self.store.update(cx, |store, cx| {
            store.set_accent_color(Some(&normalized), cx);
        });

        cx.notify();
    }

    fn import_theme_from_file(&mut self, cx: &mut Context<Self>) {
        let prompt = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!(cx, "settings.custom_theme_pick_file")),
            file_types: vec![FileDialogFilter {
                name: SharedString::new_static("Theme JSON"),
                extensions: vec![SharedString::new_static("json")],
            }],
        });

        let store = self.store.clone();
        let overlays = self.overlays.clone();

        cx.spawn(async move |_this, cx| {
            let Ok(Ok(Some(paths))) = prompt.await else {
                return;
            };

            let Some(path) = paths.into_iter().next() else {
                return;
            };

            let raw = match fs::read_to_string(&path) {
                Ok(content) => content,
                Err(err) => {
                    overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "settings.custom_theme_import_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });

                    return;
                }
            };

            store.update(cx, |store, cx| match store.import_custom_theme(&raw, cx) {
                Ok(theme) => {
                    overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(
                                cx,
                                "settings.custom_theme_imported",
                                name = theme.name.as_str()
                            ),
                            None,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "settings.custom_theme_import_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            });
        })
        .detach();
    }

    fn import_theme_from_json(&mut self, cx: &mut Context<Self>) {
        let raw = self.theme_json_input.read(cx).text().to_string();

        if raw.trim().is_empty() {
            self.theme_json_error = Some(tr!(cx, "settings.custom_theme_json_empty"));

            cx.notify();

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.import_custom_theme(&raw, cx));

        match result {
            Ok(theme) => {
                self.theme_json_open = false;
                self.theme_json_error = None;

                self.theme_json_input.update(cx, |input, cx| {
                    input.set_text_and_emit("", None, cx);
                });

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(
                            cx,
                            "settings.custom_theme_imported",
                            name = theme.name.as_str()
                        ),
                        None,
                        cx,
                    );
                });

                cx.notify();
            }
            Err(err) => {
                self.theme_json_error = Some(SharedString::from(err.to_string()));

                cx.notify();
            }
        }
    }

    fn move_status_bar_item(&mut self, index: usize, delta: isize, cx: &mut Context<Self>) {
        let mut items =
            normalize_status_bar_items(&self.store.read(cx).preferences().status_bar_items);

        let target = index as isize + delta;

        if target < 0 || (target as usize) >= items.len() {
            return;
        }

        items.swap(index, target as usize);

        self.store.update(cx, |store, cx| {
            store.set_status_bar_items(items, cx);
        });
    }

    fn render_theme_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let prefs = store.preferences();
        let custom_themes = store.custom_themes().to_vec();

        let appearance_index = match prefs.theme {
            ThemePreference::System => 0,
            ThemePreference::Light => 1,
            ThemePreference::Dark => 2,
        };

        let contrast_index = match store.contrast() {
            ThemeContrast::Default => 0,
            ThemeContrast::Strong => 1,
        };

        let locale_index = match prefs.locale {
            LocalePreference::System => 0,
            LocalePreference::En => 1,
            LocalePreference::ZhCn => 2,
        };

        let builtins = builtin_themes();

        let mut theme_ids: Vec<ThemeId> = Vec::new();
        let mut light_theme_options: Vec<SelectOption> = Vec::new();
        let mut dark_theme_options: Vec<SelectOption> = Vec::new();

        for builtin in &builtins {
            let label = match builtin.id.as_str() {
                "ocean" => tr!(cx, "settings.preset_ocean"),
                "grove" => tr!(cx, "settings.preset_grove"),
                _ => tr!(cx, "settings.preset_default"),
            };

            let (light_l, light_r) = theme_split_swatch(
                builtin,
                ThemeAppearance::Light,
                theme.bg_canvas,
                theme.accent,
            );

            let (dark_l, dark_r) =
                theme_split_swatch(builtin, ThemeAppearance::Dark, theme.accent, theme.bg_panel);

            theme_ids.push(builtin.id.clone());

            light_theme_options
                .push(SelectOption::new(label.clone()).leading_split_color(light_l, light_r));

            dark_theme_options.push(SelectOption::new(label).leading_split_color(dark_l, dark_r));
        }

        for custom in &custom_themes {
            let (light_l, light_r) = theme_split_swatch(
                custom,
                ThemeAppearance::Light,
                theme.bg_canvas,
                theme.accent,
            );

            let (dark_l, dark_r) =
                theme_split_swatch(custom, ThemeAppearance::Dark, theme.accent, theme.bg_panel);

            theme_ids.push(custom.id.clone());

            light_theme_options
                .push(SelectOption::new(custom.name.clone()).leading_split_color(light_l, light_r));

            dark_theme_options
                .push(SelectOption::new(custom.name.clone()).leading_split_color(dark_l, dark_r));
        }

        let light_index = theme_ids
            .iter()
            .position(|id| id == &prefs.light_theme_id)
            .unwrap_or(0);

        let dark_index = theme_ids
            .iter()
            .position(|id| id == &prefs.dark_theme_id)
            .unwrap_or(0);

        let light_theme_ids = theme_ids.clone();
        let dark_theme_ids = theme_ids;

        let mut code_theme_ids: Vec<String> = vec!["follow-theme".to_string()];

        let (follow_code_l, follow_code_r) = order_light_dark(theme.bg_code, theme.accent);

        let mut code_theme_options: Vec<SelectOption> = vec![
            SelectOption::new(tr!(cx, "settings.follow_theme"))
                .leading_split_color(follow_code_l, follow_code_r),
        ];

        for &(id, label) in CURATED_CODE_THEMES {
            let (code_l, code_r) = code_theme_split_swatch(id, theme.bg_code, theme.accent);

            code_theme_ids.push(id.to_string());
            code_theme_options.push(SelectOption::new(label).leading_split_color(code_l, code_r));
        }

        let code_theme_index = code_theme_ids
            .iter()
            .position(|id| id.eq_ignore_ascii_case(&prefs.code_theme))
            .unwrap_or(0);

        let diff_palettes = [
            DiffPalettePreference::FollowTheme,
            DiffPalettePreference::GithubClassic,
            DiffPalettePreference::HighContrast,
            DiffPalettePreference::ColorblindSafe,
        ];

        let diff_palette_options = vec![
            SelectOption::new(tr!(cx, "settings.follow_theme"))
                .leading_split_color(theme.diff.add_fg, theme.diff.del_fg),
            SelectOption::new(tr!(cx, "settings.diff_github_classic")).leading_split_color(
                parse_css_color("#16a34a").unwrap_or(theme.ok),
                parse_css_color("#dc2626").unwrap_or(theme.danger),
            ),
            SelectOption::new(tr!(cx, "settings.diff_high_contrast")).leading_split_color(
                parse_css_color("#22c55e").unwrap_or(theme.ok),
                parse_css_color("#f43f5e").unwrap_or(theme.danger),
            ),
            SelectOption::new(tr!(cx, "settings.diff_colorblind_safe")).leading_split_color(
                parse_css_color("#2563eb").unwrap_or(theme.accent),
                parse_css_color("#ea580c").unwrap_or(theme.warn),
            ),
        ];

        let diff_palette_index = diff_palettes
            .iter()
            .position(|&palette| palette == prefs.diff_palette)
            .unwrap_or(0);

        let active_accent = prefs.accent_color.as_deref();
        let resolved_appearance = store.resolved_appearance();

        let active_theme_id = match resolved_appearance {
            ThemeAppearance::Light => prefs.light_theme_id.as_str(),
            ThemeAppearance::Dark => prefs.dark_theme_id.as_str(),
        };

        let active_theme_file = custom_themes
            .iter()
            .find(|t| t.id.as_str() == active_theme_id)
            .or_else(|| builtins.iter().find(|t| t.id.as_str() == active_theme_id))
            .unwrap_or(&builtins[0]);

        let active_variant = match resolved_appearance {
            ThemeAppearance::Light => active_theme_file
                .variants
                .light
                .as_ref()
                .or(active_theme_file.variants.dark.as_ref()),
            ThemeAppearance::Dark => active_theme_file
                .variants
                .dark
                .as_ref()
                .or(active_theme_file.variants.light.as_ref()),
        };

        let theme_default_accent = active_variant
            .and_then(|v| parse_css_color(&v.colors.accent))
            .unwrap_or(theme.accent);

        let matched_preset_index = active_accent.and_then(|val| {
            ACCENT_PRESETS
                .iter()
                .position(|&(hex, _)| hex.eq_ignore_ascii_case(val))
        });

        let custom_option_index = ACCENT_PRESETS.len() + 1;

        let selected_accent_index = match (active_accent, matched_preset_index) {
            (None, _) => 0,
            (Some(_), Some(preset_idx)) => preset_idx + 1,
            (Some(_), None) => custom_option_index,
        };

        let mut accent_options = Vec::with_capacity(ACCENT_PRESETS.len() + 2);

        accent_options.push(
            SelectOption::new(tr!(cx, "settings.follow_theme")).leading_color(theme_default_accent),
        );

        for &(hex, label_key) in ACCENT_PRESETS {
            let color = parse_css_color(hex).unwrap_or(theme.accent);

            accent_options.push(
                SelectOption::new(translate_in_app(cx, label_key))
                    .leading_color(color)
                    .trailing_mono(hex),
            );
        }

        let custom_option = match (active_accent, matched_preset_index) {
            (Some(hex), None) => {
                let color = parse_css_color(hex).unwrap_or(theme.accent);

                SelectOption::new(tr!(cx, "settings.accent_custom_value", hex = hex))
                    .leading_color(color)
            }
            _ => {
                SelectOption::new(tr!(cx, "settings.accent_custom")).leading_icon(IconName::Pencil)
            }
        };

        accent_options.push(custom_option);

        let store_appearance = self.store.clone();
        let store_contrast = self.store.clone();
        let store_locale = self.store.clone();

        let accent_select = Select::new(
            "settings-accent-select",
            accent_options,
            selected_accent_index,
            self.open_select == Some(OpenAppearanceSelect::AccentColor),
        )
        .align(SelectAlign::Right)
        .min_width(px(176.0))
        .menu_width(px(236.0))
        .priority(APPEARANCE_SELECT_PRIORITY)
        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
            this.set_open_select(open.then_some(OpenAppearanceSelect::AccentColor), cx);
        }))
        .on_select(cx.listener(move |this, &index: &usize, window, cx| {
            this.open_select = None;

            if index == 0 {
                this.custom_accent_open = false;

                this.store.update(cx, |store, cx| {
                    store.set_accent_color(None, cx);
                });
            } else if let Some(&(hex, _)) = ACCENT_PRESETS.get(index - 1) {
                this.custom_accent_open = false;

                this.store.update(cx, |store, cx| {
                    store.set_accent_color(Some(hex), cx);
                });
            } else {
                this.custom_accent_open = true;

                let focus_handle = this.accent_hex_input.read(cx).focus_handle(cx);

                window.focus(&focus_handle, cx);
            }

            cx.notify();
        }));

        let mut accent_block = div().flex().flex_col().w_full().child(
            SettingRow::new(tr!(cx, "settings.accent"))
                .description(tr!(cx, "settings.accent_desc"))
                .control(accent_select),
        );

        if self.custom_accent_open {
            let live_raw = self.accent_hex_input.read(cx).text().trim().to_string();

            let live_normalized = if live_raw.starts_with('#') {
                live_raw
            } else {
                format!("#{live_raw}")
            };

            let preview_color = parse_css_color(&live_normalized).unwrap_or(theme.accent);

            let custom_hex_drawer = div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .px(px(16.0))
                .pb(px(12.0))
                .child(
                    div()
                        .size(px(18.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border_strong)
                        .bg(preview_color),
                )
                .child(div().w(px(140.0)).child(self.accent_hex_input.clone()))
                .child(
                    Button::new("settings-accent-apply", tr!(cx, "common.apply"))
                        .size(UiSize::Xs)
                        .primary()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.apply_custom_accent(cx);
                        })),
                )
                .child(
                    Button::new("settings-accent-cancel", tr!(cx, "common.cancel"))
                        .size(UiSize::Xs)
                        .ghost()
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.custom_accent_open = false;

                            cx.notify();
                        })),
                );

            accent_block = accent_block.child(custom_hex_drawer);
        }

        let accent_row = accent_block;

        SettingGroup::new()
            .title(tr!(cx, "settings.appearance_theme_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.theme")).control(
                    SegmentedControl::new(
                        "settings-appearance-mode",
                        vec![
                            SegmentOption::text(tr!(cx, "settings.system_mode")),
                            SegmentOption::text(tr!(cx, "settings.light_mode")),
                            SegmentOption::text(tr!(cx, "settings.dark_mode")),
                        ],
                        appearance_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_appearance.update(cx, |store, cx| {
                            let next = match index {
                                1 => ThemePreference::Light,
                                2 => ThemePreference::Dark,
                                _ => ThemePreference::System,
                            };

                            store.set_theme_preference(next, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.light_theme"))
                    .description(tr!(cx, "settings.light_theme_desc"))
                    .control(
                        Select::new(
                            "settings-light-theme-select",
                            light_theme_options,
                            light_index,
                            self.open_select == Some(OpenAppearanceSelect::LightTheme),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(176.0))
                        .priority(APPEARANCE_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.set_open_select(
                                open.then_some(OpenAppearanceSelect::LightTheme),
                                cx,
                            );
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                this.open_select = None;

                                if let Some(theme_id) = light_theme_ids.get(index).cloned() {
                                    this.store.update(cx, |store, cx| {
                                        store.set_light_theme_id(theme_id, cx);
                                    });
                                }

                                cx.notify();
                            },
                        )),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.dark_theme"))
                    .description(tr!(cx, "settings.dark_theme_desc"))
                    .control(
                        Select::new(
                            "settings-dark-theme-select",
                            dark_theme_options,
                            dark_index,
                            self.open_select == Some(OpenAppearanceSelect::DarkTheme),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(176.0))
                        .priority(APPEARANCE_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.set_open_select(
                                open.then_some(OpenAppearanceSelect::DarkTheme),
                                cx,
                            );
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                this.open_select = None;

                                if let Some(theme_id) = dark_theme_ids.get(index).cloned() {
                                    this.store.update(cx, |store, cx| {
                                        store.set_dark_theme_id(theme_id, cx);
                                    });
                                }

                                cx.notify();
                            },
                        )),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.contrast")).control(
                    SegmentedControl::new(
                        "settings-contrast",
                        vec![
                            SegmentOption::text(tr!(cx, "settings.contrast_default")),
                            SegmentOption::text(tr!(cx, "settings.contrast_strong")),
                        ],
                        contrast_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_contrast.update(cx, |store, cx| {
                            let next = if index == 1 {
                                ThemeContrast::Strong
                            } else {
                                ThemeContrast::Default
                            };

                            store.set_contrast(next, cx);
                        });
                    }),
                ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.language")).control(
                    SegmentedControl::new(
                        "settings-locale",
                        vec![
                            SegmentOption::text(tr!(cx, "settings.system_mode")),
                            SegmentOption::text("English"),
                            SegmentOption::text("中文"),
                        ],
                        locale_index,
                    )
                    .on_select(move |&index, _window, cx| {
                        store_locale.update(cx, |store, cx| {
                            let next = match index {
                                1 => LocalePreference::En,
                                2 => LocalePreference::ZhCn,
                                _ => LocalePreference::System,
                            };

                            store.set_locale_preference(next, cx);
                        });
                    }),
                ),
            )
            .row(
                div()
                    .debug_selector(|| "settings-accent-row".to_string())
                    .w_full()
                    .child(accent_row),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.code_theme"))
                    .description(tr!(cx, "settings.code_theme_desc"))
                    .control(
                        Select::new(
                            "settings-code-theme-select",
                            code_theme_options,
                            code_theme_index,
                            self.open_select == Some(OpenAppearanceSelect::CodeTheme),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(176.0))
                        .priority(APPEARANCE_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.set_open_select(
                                open.then_some(OpenAppearanceSelect::CodeTheme),
                                cx,
                            );
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                this.open_select = None;

                                if let Some(theme_id) = code_theme_ids.get(index) {
                                    this.store.update(cx, |store, cx| {
                                        store.set_code_theme(theme_id, cx);
                                    });
                                }

                                cx.notify();
                            },
                        )),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.diff_palette"))
                    .description(tr!(cx, "settings.diff_palette_desc"))
                    .control(
                        Select::new(
                            "settings-diff-palette-select",
                            diff_palette_options,
                            diff_palette_index,
                            self.open_select == Some(OpenAppearanceSelect::DiffPalette),
                        )
                        .align(SelectAlign::Right)
                        .min_width(px(176.0))
                        .priority(APPEARANCE_SELECT_PRIORITY)
                        .on_open_change(cx.listener(|this, &open: &bool, _window, cx| {
                            this.set_open_select(
                                open.then_some(OpenAppearanceSelect::DiffPalette),
                                cx,
                            );
                        }))
                        .on_select(cx.listener(
                            move |this, &index: &usize, _window, cx| {
                                this.open_select = None;

                                if let Some(&palette) = diff_palettes.get(index) {
                                    this.store.update(cx, |store, cx| {
                                        store.set_diff_palette(palette, cx);
                                    });
                                }

                                cx.notify();
                            },
                        )),
                    ),
            )
            .into_any_element()
    }

    fn render_custom_themes_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let custom_themes = store.custom_themes().to_vec();
        let themes_dir = store.bridge().themes_dir();

        let actions = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                Button::new(
                    "settings-import-theme-file",
                    tr!(cx, "settings.custom_theme_import_file"),
                )
                .size(UiSize::Xs)
                .secondary()
                .icon(IconName::Plus)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.import_theme_from_file(cx);
                })),
            )
            .child(
                Button::new(
                    "settings-paste-theme-json",
                    tr!(cx, "settings.custom_theme_paste_json"),
                )
                .size(UiSize::Xs)
                .secondary()
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.theme_json_open = !this.theme_json_open;
                    this.theme_json_error = None;

                    cx.notify();
                })),
            )
            .child(
                Button::new(
                    "settings-copy-theme-template",
                    tr!(cx, "settings.custom_theme_copy_template"),
                )
                .size(UiSize::Xs)
                .ghost()
                .icon(IconName::Copy)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        CUSTOM_THEME_TEMPLATE.to_string(),
                    ));

                    this.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "settings.custom_theme_template_copied"),
                            None,
                            cx,
                        );
                    });
                })),
            )
            .child(
                Button::new(
                    "settings-open-themes-folder",
                    tr!(cx, "settings.custom_theme_open_folder"),
                )
                .size(UiSize::Xs)
                .ghost()
                .icon(IconName::FolderOpen)
                .on_click(move |_event, _window, cx| {
                    let _ = fs::create_dir_all(&themes_dir);

                    cx.reveal_path(&themes_dir);
                }),
            )
            .child(
                IconButton::new("settings-refresh-themes", IconName::RefreshCw)
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.store.update(cx, |store, cx| {
                            store.refresh_custom_themes(cx);
                        });
                    })),
            );

        let mut body = div().flex().flex_col().gap(px(10.0)).child(actions);

        if self.theme_json_open {
            let mut drawer = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(10.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.bg_frame)
                .child(self.theme_json_input.clone());

            if let Some(error) = &self.theme_json_error {
                drawer = drawer.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.danger)
                        .child(error.clone()),
                );
            }

            drawer = drawer.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("settings-cancel-theme-json", tr!(cx, "common.cancel"))
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.theme_json_open = false;
                                this.theme_json_error = None;

                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("settings-submit-theme-json", tr!(cx, "common.import"))
                            .size(UiSize::Xs)
                            .primary()
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.import_theme_from_json(cx);
                            })),
                    ),
            );

            body = body.child(drawer);
        }

        if custom_themes.is_empty() {
            body = body.child(
                div()
                    .text_size(px(12.5))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "settings.custom_themes_empty")),
            );
        } else {
            let mut chips = div().flex().items_center().flex_wrap().gap(px(8.0));

            for (index, custom) in custom_themes.into_iter().enumerate() {
                let theme_id = custom.id.clone();
                let theme_name = custom.name.clone();

                chips = chips.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .pl(px(10.0))
                        .pr(px(4.0))
                        .py(px(4.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_control)
                        .child(
                            div()
                                .text_size(px(12.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(custom.name),
                        )
                        .child(
                            IconButton::new(("settings-delete-custom-theme", index), IconName::X)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _event, _window, cx| {
                                    let res = this.store.update(cx, |store, cx| {
                                        store.delete_custom_theme(&theme_id, cx)
                                    });

                                    match res {
                                        Ok(_) => {
                                            this.overlays.update(cx, |overlays, cx| {
                                                overlays.push_toast(
                                                    ToastTone::Info,
                                                    tr!(
                                                        cx,
                                                        "settings.custom_theme_deleted",
                                                        name = theme_name.as_str()
                                                    ),
                                                    None,
                                                    cx,
                                                );
                                            });
                                        }
                                        Err(err) => {
                                            this.overlays.update(cx, |overlays, cx| {
                                                overlays.push_toast(
                                                    ToastTone::Error,
                                                    tr!(cx, "settings.custom_theme_delete_failed"),
                                                    Some(SharedString::from(err.to_string())),
                                                    cx,
                                                );
                                            });
                                        }
                                    }
                                })),
                        ),
                );
            }

            body = body.child(chips);
        }

        SettingGroup::new()
            .title(tr!(cx, "settings.custom_themes"))
            .subtitle(tr!(cx, "settings.custom_themes_desc"))
            .row(div().px(px(16.0)).py(px(12.0)).child(body))
            .into_any_element()
    }

    fn render_typography_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let prefs = self.store.read(cx).preferences();
        let font_size = prefs.font_size;

        let width_index = match prefs.chat_width {
            ChatWidthPreference::Comfortable => 0,
            ChatWidthPreference::Wide => 1,
            ChatWidthPreference::Full => 2,
        };

        let antialiasing_index = match prefs.font_antialiasing {
            FontAntialiasing::Subpixel => 0,
            FontAntialiasing::Grayscale => 1,
            FontAntialiasing::Off => 2,
        };

        let store_antialiasing = self.store.clone();
        let store_width = self.store.clone();
        let default_ui_font = self.store.read(cx).default_ui_font_family().clone();
        let default_mono_font = self.store.read(cx).default_mono_font_family().clone();

        let mut font_size_ctrl = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                IconButton::new("settings-font-size-dec", IconName::Minus)
                    .size(UiSize::Sm)
                    .outline()
                    .disabled(font_size <= CHAT_FONT_SIZE_MIN + f32::EPSILON)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.step_chat_font_size(-1, cx);
                    })),
            )
            .child(
                div()
                    .debug_selector(|| "settings-font-size-input".to_string())
                    .w(px(80.0))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                        match event.keystroke.key.as_str() {
                            "up" => {
                                cx.stop_propagation();

                                this.step_chat_font_size(1, cx);
                            }
                            "down" => {
                                cx.stop_propagation();

                                this.step_chat_font_size(-1, cx);
                            }
                            _ => {}
                        }
                    }))
                    .child(self.font_size_input.clone()),
            )
            .child(
                IconButton::new("settings-font-size-inc", IconName::Plus)
                    .size(UiSize::Sm)
                    .outline()
                    .disabled(font_size >= CHAT_FONT_SIZE_MAX - f32::EPSILON)
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.step_chat_font_size(1, cx);
                    })),
            );

        if (font_size - CHAT_FONT_SIZE_DEFAULT).abs() > f32::EPSILON {
            font_size_ctrl = font_size_ctrl.child(
                IconButton::new("settings-font-size-reset", IconName::RotateCcw)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(|this, _event, _window, cx| {
                        this.last_synced_font_size = CHAT_FONT_SIZE_DEFAULT;

                        this.font_size_input.update(cx, |input, cx| {
                            input.set_value(format_chat_font_size(CHAT_FONT_SIZE_DEFAULT), cx);
                        });

                        this.store.update(cx, |store, cx| {
                            store.set_chat_font_size(CHAT_FONT_SIZE_DEFAULT, cx);
                        });
                    })),
            );
        }

        let is_live_preview = self.font_preview_override.is_some()
            || self.ui_font_preview_override.is_some()
            || self.mono_font_preview_override.is_some();

        let effective_preview_font: SharedString = match &self.font_preview_override {
            Some(Some(family)) => family.clone(),
            Some(None) => theme.ui_font_family.clone(),
            None => match &self.ui_font_preview_override {
                Some(Some(family)) => family.clone(),
                Some(None) => default_ui_font.clone(),
                None => theme
                    .chat_font_family
                    .clone()
                    .unwrap_or_else(|| theme.ui_font_family.clone()),
            },
        };

        let effective_mono_preview_font: SharedString = match &self.mono_font_preview_override {
            Some(Some(family)) => family.clone(),
            Some(None) => default_mono_font.clone(),
            None => theme.mono_font_family.clone(),
        };

        let preview_font_label: SharedString =
            if let Some(override_choice) = &self.mono_font_preview_override {
                override_choice.clone().unwrap_or_else(|| {
                    cx.t_args(
                        "settings.font_default_with_name",
                        &[("name", default_mono_font.as_ref())],
                    )
                })
            } else if let Some(override_choice) = &self.ui_font_preview_override {
                override_choice.clone().unwrap_or_else(|| {
                    let display = ui_font_display_name(default_ui_font.as_ref());

                    cx.t_args(
                        "settings.font_default_with_name",
                        &[("name", display.as_ref())],
                    )
                })
            } else if let Some(override_choice) = &self.font_preview_override {
                override_choice
                    .clone()
                    .unwrap_or_else(|| tr!(cx, "settings.font_system_default"))
            } else {
                theme
                    .chat_font_family
                    .clone()
                    .unwrap_or_else(|| ui_font_display_name(theme.ui_font_family.as_ref()))
            };

        let mut preview_caption_left = div().flex().items_center().gap(px(6.0)).min_w_0();

        if is_live_preview {
            preview_caption_left = preview_caption_left.child(
                div()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded_full()
                    .bg(theme.accent_soft)
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.accent)
                    .child(tr!(cx, "settings.font_preview_badge")),
            );
        }

        preview_caption_left = preview_caption_left.child(
            div()
                .truncate()
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if is_live_preview {
                    theme.fg_primary
                } else {
                    theme.fg_muted
                })
                .child(preview_font_label),
        );

        let preview_sample = div()
            .w_full()
            .font_family(effective_preview_font)
            .text_size(px(theme.typography.chat_font_size))
            .line_height(px(
                theme.typography.chat_font_size * theme.typography.chat_line_height
            ))
            .text_color(theme.fg_primary)
            .child(tr!(cx, "settings.typography_preview_sample"));

        let mono_preview_sample = div()
            .w_full()
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .bg(theme.bg_code)
            .font_family(effective_mono_preview_font)
            .text_size(px(theme.typography.code_font_size))
            .line_height(px(theme.typography.code_font_size * 1.45))
            .text_color(theme.fg_secondary)
            .child(tr!(cx, "settings.typography_mono_preview_sample"));

        let preview_box = div()
            .w_full()
            .px(px(12.0))
            .py(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(if is_live_preview {
                theme.accent_border
            } else {
                theme.border_subtle
            })
            .bg(theme.bg_frame)
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(preview_caption_left)
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .flex_shrink_0()
                            .child(format!("{} px", format_chat_font_size(font_size))),
                    ),
            )
            .child(preview_sample)
            .child(mono_preview_sample);

        let font_family_block = div()
            .flex()
            .flex_col()
            .w_full()
            .child(
                SettingRow::new(tr!(cx, "settings.chat_font_family"))
                    .description(tr!(cx, "settings.chat_font_family_desc"))
                    .control(self.font_select.clone()),
            )
            .child(div().px(px(16.0)).pb(px(12.0)).child(preview_box));

        SettingGroup::new()
            .title(tr!(cx, "settings.typography_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.ui_font_family"))
                    .description(tr!(cx, "settings.ui_font_family_desc"))
                    .control(self.ui_font_select.clone()),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.mono_font_family"))
                    .description(tr!(cx, "settings.mono_font_family_desc"))
                    .control(self.mono_font_select.clone()),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.font_antialiasing"))
                    .description(tr!(cx, "settings.font_antialiasing_desc"))
                    .control(
                        SegmentedControl::new(
                            "settings-font-antialiasing",
                            vec![
                                SegmentOption::text(tr!(cx, "settings.font_antialiasing_subpixel")),
                                SegmentOption::text(tr!(
                                    cx,
                                    "settings.font_antialiasing_grayscale"
                                )),
                                SegmentOption::text(tr!(cx, "settings.font_antialiasing_off")),
                            ],
                            antialiasing_index,
                        )
                        .on_select(move |&index, _window, cx| {
                            store_antialiasing.update(cx, |store, cx| {
                                let next = match index {
                                    1 => FontAntialiasing::Grayscale,
                                    2 => FontAntialiasing::Off,
                                    _ => FontAntialiasing::Subpixel,
                                };

                                store.set_font_antialiasing(next, cx);
                            });
                        }),
                    ),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.chat_font_size"))
                    .description(tr!(cx, "settings.chat_font_size_desc"))
                    .control(font_size_ctrl),
            )
            .row(font_family_block)
            .row(
                SettingRow::new(tr!(cx, "settings.chat_width"))
                    .description(tr!(cx, "settings.chat_width_desc"))
                    .control(
                        SegmentedControl::new(
                            "settings-chat-width",
                            vec![
                                SegmentOption::text(tr!(cx, "settings.chat_width_comfortable")),
                                SegmentOption::text(tr!(cx, "settings.chat_width_wide")),
                                SegmentOption::text(tr!(cx, "settings.chat_width_full")),
                            ],
                            width_index,
                        )
                        .on_select(move |&index, _window, cx| {
                            store_width.update(cx, |store, cx| {
                                let next = match index {
                                    1 => ChatWidthPreference::Wide,
                                    2 => ChatWidthPreference::Full,
                                    _ => ChatWidthPreference::Comfortable,
                                };

                                store.set_chat_width(next, cx);
                            });
                        }),
                    ),
            )
            .into_any_element()
    }

    fn render_status_bar_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let items = normalize_status_bar_items(&self.store.read(cx).preferences().status_bar_items);
        let total = items.len();
        let store_reset = self.store.clone();

        let mut group = SettingGroup::new()
            .title(tr!(cx, "settings.status_bar_group"))
            .subtitle(tr!(cx, "settings.status_bar_group_desc"));

        for (index, item) in items.into_iter().enumerate() {
            let item_id = item.id;
            let store_toggle = self.store.clone();

            let label = match item_id {
                StatusBarItemId::GitBranch => tr!(cx, "status_bar.git_branch"),
                StatusBarItemId::Ttft => tr!(cx, "status_bar.ttft"),
                StatusBarItemId::CacheHitRate => tr!(cx, "status_bar.cache_hit_rate"),
                StatusBarItemId::TokensPerSec => tr!(cx, "status_bar.tokens_per_sec"),
            };

            let controls = div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(
                    IconButton::new(("settings-status-up", index), IconName::ChevronUp)
                        .size(UiSize::Xs)
                        .ghost()
                        .disabled(index == 0)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.move_status_bar_item(index, -1, cx);
                        })),
                )
                .child(
                    IconButton::new(("settings-status-down", index), IconName::ChevronDown)
                        .size(UiSize::Xs)
                        .ghost()
                        .disabled(index + 1 >= total)
                        .on_click(cx.listener(move |this, _event, _window, cx| {
                            this.move_status_bar_item(index, 1, cx);
                        })),
                )
                .child(div().w(px(6.0)))
                .child(
                    ToggleSwitch::new(("settings-status-toggle", index), item.visible).on_toggle(
                        move |_checked, _window, cx| {
                            store_toggle.update(cx, |store, cx| {
                                store.toggle_status_bar_item(item_id, cx);
                            });
                        },
                    ),
                );

            group = group.row(SettingRow::new(label).control(controls));
        }

        group = group.row(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(16.0))
                .py(px(10.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted)
                        .child(
                            Icon::new(IconName::Info)
                                .size(px(12.0))
                                .color(theme.fg_muted),
                        )
                        .child(tr!(cx, "settings.status_bar_order_hint")),
                )
                .child(
                    Button::new(
                        "settings-status-bar-reset",
                        tr!(cx, "settings.reset_default"),
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .icon(IconName::RotateCcw)
                    .on_click(move |_event, _window, cx| {
                        store_reset.update(cx, |store, cx| {
                            store.reset_status_bar_items(cx);
                        });
                    }),
                ),
        );

        group.into_any_element()
    }
}

impl Render for AppearanceSettingsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.font_size_blur_sub.is_none() {
            let input_focus = self.font_size_input.read(cx).focus_handle(cx);

            self.font_size_blur_sub =
                Some(cx.on_blur(&input_focus, window, |this, _window, cx| {
                    this.commit_font_size_input(cx);
                }));
        }

        if self.pending_restore_focus {
            self.pending_restore_focus = false;

            window.focus(&self.focus_handle, cx);
        }

        div()
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(self.render_theme_section(cx))
            .child(self.render_custom_themes_section(cx))
            .child(self.render_typography_section(cx))
            .child(self.render_status_bar_section(cx))
    }
}

fn format_chat_font_size(size: f32) -> String {
    let clamped = clamp_chat_font_size(f64::from(size));

    if (clamped - clamped.round()).abs() < 0.01 {
        format!("{}", clamped.round() as u16)
    } else {
        format!("{clamped:.1}")
    }
}

fn strip_px_suffix(raw: &str) -> &str {
    let trimmed = raw.trim();

    trimmed
        .strip_suffix("px")
        .or_else(|| trimmed.strip_suffix("PX"))
        .or_else(|| trimmed.strip_suffix("Px"))
        .or_else(|| trimmed.strip_suffix("pX"))
        .unwrap_or(trimmed)
        .trim()
}

fn parse_raw_font_size(raw: &str) -> Option<f64> {
    let digits = strip_px_suffix(raw);

    if digits.is_empty() {
        return None;
    }

    let mut dot_count = 0usize;
    let mut digit_count = 0usize;

    for byte in digits.bytes() {
        if byte == b'.' {
            dot_count += 1;

            if dot_count > 1 {
                return None;
            }
        } else if byte.is_ascii_digit() {
            digit_count += 1;
        } else {
            return None;
        }
    }

    if digit_count == 0 {
        return None;
    }

    digits.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn parse_live_font_size_input(raw: &str) -> Option<f32> {
    let stripped = strip_px_suffix(raw);

    if stripped.ends_with('.') {
        return None;
    }

    let value = parse_raw_font_size(raw)?;
    let min = f64::from(CHAT_FONT_SIZE_MIN);
    let max = f64::from(CHAT_FONT_SIZE_MAX);

    if !(min..=max).contains(&value) {
        return None;
    }

    let doubled = value * 2.0;

    if (doubled - doubled.round()).abs() > 1e-6 {
        return None;
    }

    Some(clamp_chat_font_size(value))
}

fn parse_clamped_font_size_input(raw: &str) -> Option<f32> {
    parse_raw_font_size(raw).map(clamp_chat_font_size)
}

fn order_light_dark(a: Hsla, b: Hsla) -> (Hsla, Hsla) {
    if a.l >= b.l { (a, b) } else { (b, a) }
}

fn theme_split_swatch(
    file: &CustomThemeFile,
    appearance: ThemeAppearance,
    fallback_light: Hsla,
    fallback_dark: Hsla,
) -> (Hsla, Hsla) {
    let variant = match appearance {
        ThemeAppearance::Light => file.variants.light.as_ref().or(file.variants.dark.as_ref()),
        ThemeAppearance::Dark => file.variants.dark.as_ref().or(file.variants.light.as_ref()),
    };

    let Some(variant) = variant else {
        return order_light_dark(fallback_light, fallback_dark);
    };

    let surface = match appearance {
        ThemeAppearance::Light => parse_css_color(&variant.colors.bg_sidebar)
            .or_else(|| parse_css_color(&variant.colors.bg_app))
            .unwrap_or(fallback_light),
        ThemeAppearance::Dark => parse_css_color(&variant.colors.bg_panel)
            .or_else(|| parse_css_color(&variant.colors.bg_app))
            .unwrap_or(fallback_dark),
    };

    let accent = parse_css_color(&variant.colors.accent).unwrap_or(fallback_dark);

    order_light_dark(surface, accent)
}

fn code_theme_split_swatch(id: &str, fallback_light: Hsla, fallback_dark: Hsla) -> (Hsla, Hsla) {
    let pair = match id {
        "github-light" => Some(("#ffffff", "#24292e")),
        "one-half-light" => Some(("#fafafa", "#383a42")),
        "one-half-dark" => Some(("#61afef", "#282c34")),
        "catppuccin-latte" => Some(("#eff1f5", "#8839ef")),
        "catppuccin-frappe" => Some(("#ca9ee6", "#303446")),
        "catppuccin-macchiato" => Some(("#c6a0f6", "#24273a")),
        "catppuccin-mocha" => Some(("#cba6f7", "#1e1e2e")),
        "nord" => Some(("#88c0d0", "#2e3440")),
        "dracula" => Some(("#bd93f9", "#282a36")),
        "gruvbox-light" => Some(("#fbf1c7", "#98971a")),
        "gruvbox-dark" => Some(("#fabd2f", "#282828")),
        "solarized-light" => Some(("#fdf6e3", "#268bd2")),
        "solarized-dark" => Some(("#2aa198", "#002b36")),
        "monokai" => Some(("#a6e22e", "#272822")),
        "zenburn" => Some(("#f0dfaf", "#3f3f3f")),
        _ => None,
    };

    match pair {
        Some((light_hex, dark_hex)) => {
            let l = parse_css_color(light_hex).unwrap_or(fallback_light);
            let r = parse_css_color(dark_hex).unwrap_or(fallback_dark);

            order_light_dark(l, r)
        }
        None => order_light_dark(fallback_light, fallback_dark),
    }
}
