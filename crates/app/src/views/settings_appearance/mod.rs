//! Appearance settings panel covering independent light/dark themes, custom JSON theme management,
//! accent color presets and custom hex, syntax/diff palettes, typography, chat width, and status bar order.

mod custom_themes_section;
mod status_bar_section;
mod typography_section;

use gpui::{
    AnyElement, AppContext, Context, Entity, FocusHandle, Focusable, Hsla, InteractiveElement,
    IntoElement, ParentElement, Render, SharedString, Styled, Subscription, Window, div, px,
};
use nmd_base::id::ThemeId;
use nmd_chat_ui::{ActiveDiffTheme, CURATED_CODE_THEMES};
use nmd_i18n::{UiLocale, tr, translate_in_app};
use nmd_protocol::theme::ThemeAppearance;
use nmd_storage::preferences::{LocalePreference, ThemePreference};
use nmd_storage::theme::{CustomThemeFile, DiffPalettePreference, builtin_themes};
#[cfg(test)]
use nmd_ui::FontSelect;
use nmd_ui::{
    ActiveTheme, Button, IconName, OVERLAY_PRIORITY_DIALOG, Select, SelectAlign, SelectOption,
    SettingGroup, SettingRow, TextInputEvent, TextInputView, Theme, ThemeContrast, UiSize,
    ensure_system_fonts_loaded, parse_css_color,
};

use self::custom_themes_section::CustomThemesSection;
use self::status_bar_section::StatusBarEditorSection;
#[cfg(test)]
use self::typography_section::TypographyTestHandles;
use self::typography_section::{TypographySection, TypographySectionEvent};
use super::ShellOverlayState;
use super::settings_helpers::{OverlayToastExt, enum_segmented_control};
use super::settings_terminal_appearance::TerminalAppearanceSection;
use crate::app_state::AppState;

const APPEARANCE_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 5;

const ACCENT_PRESETS: &[(&str, &str)] = &[
    ("#2F75C3", "settings.accent_cobalt"),
    ("#10B981", "settings.accent_emerald"),
    ("#8B5CF6", "settings.accent_violet"),
    ("#F59E0B", "settings.accent_amber"),
    ("#F43F5E", "settings.accent_rose"),
    ("#06B6D4", "settings.accent_cyan"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenAppearanceSelect {
    LightTheme,
    DarkTheme,
    AccentColor,
    CodeTheme,
    DiffPalette,
}

pub(crate) struct AppearanceSettingsPanel {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    focus_handle: FocusHandle,
    open_select: Option<OpenAppearanceSelect>,
    custom_accent_open: bool,
    accent_hex_input: Entity<TextInputView>,
    last_synced_accent: Option<String>,
    custom_themes: Entity<CustomThemesSection>,
    typography: Entity<TypographySection>,
    terminal_appearance: Entity<TerminalAppearanceSection>,
    status_bar: Entity<StatusBarEditorSection>,
    #[cfg(test)]
    typography_test_handles: TypographyTestHandles,
    _subscriptions: Vec<Subscription>,
}

impl AppearanceSettingsPanel {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_accent = store.read(cx).preferences().accent_color.clone();

        let accent_hex_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder("#2F75C3")
                .value(initial_accent.as_deref().unwrap_or(""))
        });

        let custom_themes =
            cx.new(|cx| CustomThemesSection::new(store.clone(), overlays.clone(), cx));

        let typography = cx.new(|cx| TypographySection::new(store.clone(), overlays.clone(), cx));

        let terminal_appearance =
            cx.new(|cx| TerminalAppearanceSection::new(store.clone(), overlays.clone(), cx));

        let status_bar =
            cx.new(|cx| StatusBarEditorSection::new(store.clone(), overlays.clone(), cx));

        #[cfg(test)]
        let typography_test_handles = typography.read(cx).test_handles();

        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            if !this
                .overlays
                .read(cx)
                .is_settings_section_active(super::settings_dialog::SettingsSection::Appearance)
            {
                return;
            }

            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;

            this.sync_from_store(&store, cx);
        });

        let accent_sub = cx.subscribe(&accent_hex_input, |this, _input, event, cx| match event {
            TextInputEvent::Submit(_) => this.apply_custom_accent(cx),
            TextInputEvent::Escape => {
                this.custom_accent_open = false;

                cx.notify();
            }
            TextInputEvent::Changed(_) => cx.notify(),
        });

        let typography_sub = cx.subscribe(&typography, |this, _section, event, cx| match event {
            TypographySectionEvent::FontSelectOpened => {
                if this.open_select.take().is_some() {
                    cx.notify();
                }
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            store,
            overlays,
            focus_handle: cx.focus_handle(),
            open_select: None,
            custom_accent_open: false,
            accent_hex_input,
            last_synced_accent: initial_accent,
            custom_themes,
            typography,
            terminal_appearance,
            status_bar,
            #[cfg(test)]
            typography_test_handles,
            _subscriptions: vec![store_sub, accent_sub, typography_sub, theme_sub, locale_sub],
        }
    }

    fn sync_from_store(&mut self, store: &Entity<AppState>, cx: &mut Context<Self>) {
        let accent = store.read(cx).preferences().accent_color.clone();

        if self.last_synced_accent != accent {
            self.last_synced_accent = accent.clone();

            self.accent_hex_input.update(cx, |input, cx| {
                input.set_value(accent.as_deref().unwrap_or(""), cx);
            });
        }

        cx.notify();
    }

    pub fn on_activated(&mut self, cx: &mut Context<Self>) {
        ensure_system_fonts_loaded(cx, false);

        let store = self.store.clone();

        self.sync_from_store(&store, cx);

        self.typography
            .update(cx, |section, cx| section.sync_from_store(&store, cx));
    }

    #[cfg(test)]
    pub(crate) fn ui_font_select_for_test(&self) -> &Entity<FontSelect> {
        &self.typography_test_handles.ui_font_select
    }

    #[cfg(test)]
    pub(crate) fn mono_font_select_for_test(&self) -> &Entity<FontSelect> {
        &self.typography_test_handles.mono_font_select
    }

    #[cfg(test)]
    pub(crate) fn font_select_for_test(&self) -> &Entity<FontSelect> {
        &self.typography_test_handles.chat_font_select
    }

    #[cfg(test)]
    pub(crate) fn font_size_input_for_test(&self) -> &Entity<TextInputView> {
        &self.typography_test_handles.chat_font_size_input
    }

    #[cfg(test)]
    pub(crate) fn transcript_font_size_input_for_test(&self) -> &Entity<TextInputView> {
        &self.typography_test_handles.transcript_font_size_input
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        self.typography
            .update(cx, |section, cx| section.close_transient_popovers(cx));

        self.custom_themes
            .update(cx, |section, cx| section.close_transient_popovers(cx));

        self.terminal_appearance
            .update(cx, |section, cx| section.close_transient_popovers(cx));

        if self.open_select.is_some() || self.custom_accent_open {
            self.open_select = None;
            self.custom_accent_open = false;

            cx.notify();
        }
    }

    pub fn has_active_submodal(&self, cx: &Context<Self>) -> bool {
        self.open_select.is_some()
            || self.custom_accent_open
            || self.typography.read(cx).has_active_submodal(cx)
            || self.custom_themes.read(cx).has_active_submodal()
            || self.terminal_appearance.read(cx).has_active_submodal(cx)
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self
            .typography
            .update(cx, |section, cx| section.dismiss_active_submodal(cx))
        {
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

        if self
            .custom_themes
            .update(cx, |section, cx| section.dismiss_active_submodal(cx))
        {
            return true;
        }

        self.terminal_appearance
            .update(cx, |section, cx| section.dismiss_active_submodal(cx))
    }

    fn set_open_select(&mut self, target: Option<OpenAppearanceSelect>, cx: &mut Context<Self>) {
        if target.is_some() {
            self.typography
                .update(cx, |section, cx| section.close_font_selects(cx));
        }

        self.open_select = target;

        cx.notify();
    }

    fn render_appearance_select(
        &self,
        id: &'static str,
        select_kind: OpenAppearanceSelect,
        options: Vec<SelectOption>,
        selected_index: usize,
        on_select: impl Fn(&mut Self, usize, &mut Window, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> Select {
        Select::new(
            id,
            options,
            selected_index,
            self.open_select == Some(select_kind),
        )
        .align(SelectAlign::Right)
        .min_width(px(176.0))
        .priority(APPEARANCE_SELECT_PRIORITY)
        .on_open_change(cx.listener(move |this, &open: &bool, _window, cx| {
            this.set_open_select(open.then_some(select_kind), cx);
        }))
        .on_select(cx.listener(move |this, &index: &usize, window, cx| {
            this.open_select = None;

            on_select(this, index, window, cx);

            cx.notify();
        }))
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
            let title = tr!(cx, "settings.accent_invalid_title");

            self.overlays
                .toast_warn(title, Some(SharedString::from(normalized)), cx);

            return;
        }

        self.custom_accent_open = false;

        self.store.update(cx, |store, cx| {
            store.set_accent_color(Some(&normalized), cx);
        });

        cx.notify();
    }

    fn render_theme_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store = self.store.read(cx);
        let prefs = store.preferences();
        let custom_themes = store.custom_themes().to_vec();

        let theme_pref = prefs.theme;
        let contrast = store.contrast();
        let locale_pref = prefs.locale;

        let builtins = builtin_themes();

        let mut theme_ids: Vec<ThemeId> = Vec::new();
        let mut light_theme_options: Vec<SelectOption> = Vec::new();
        let mut dark_theme_options: Vec<SelectOption> = Vec::new();

        let mut push_theme = |file: &CustomThemeFile, label: SharedString| {
            let (light_l, light_r) =
                theme_split_swatch(file, ThemeAppearance::Light, theme.bg_canvas, theme.accent);

            let (dark_l, dark_r) =
                theme_split_swatch(file, ThemeAppearance::Dark, theme.accent, theme.bg_panel);

            theme_ids.push(file.id.clone());

            light_theme_options
                .push(SelectOption::new(label.clone()).leading_split_color(light_l, light_r));

            dark_theme_options.push(SelectOption::new(label).leading_split_color(dark_l, dark_r));
        };

        for builtin in &builtins {
            let label = match builtin.id.as_str() {
                "ocean" => tr!(cx, "settings.preset_ocean"),
                "grove" => tr!(cx, "settings.preset_grove"),
                _ => tr!(cx, "settings.preset_default"),
            };

            push_theme(builtin, label);
        }

        for custom in &custom_themes {
            push_theme(custom, SharedString::from(custom.name.clone()));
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

        let diff_theme = cx.diff_theme();

        let diff_palette_options = vec![
            SelectOption::new(tr!(cx, "settings.follow_theme"))
                .leading_split_color(diff_theme.add_fg, diff_theme.del_fg),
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

        let accent_select = self
            .render_appearance_select(
                "settings-accent-select",
                OpenAppearanceSelect::AccentColor,
                accent_options,
                selected_accent_index,
                move |this, index, window, cx| {
                    if index == 0 {
                        this.custom_accent_open = false;

                        this.store
                            .update(cx, |store, cx| store.set_accent_color(None, cx));
                    } else if let Some(&(hex, _)) = ACCENT_PRESETS.get(index - 1) {
                        this.custom_accent_open = false;

                        this.store
                            .update(cx, |store, cx| store.set_accent_color(Some(hex), cx));
                    } else {
                        this.custom_accent_open = true;

                        let focus_handle = this.accent_hex_input.read(cx).focus_handle(cx);

                        window.focus(&focus_handle, cx);
                    }
                },
                cx,
            )
            .menu_width(px(236.0));

        let mut accent_block = div()
            .flex()
            .flex_col()
            .w_full()
            .child(SettingRow::new(tr!(cx, "settings.accent")).control(accent_select));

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
                SettingRow::new(tr!(cx, "settings.theme")).control(enum_segmented_control(
                    "settings-appearance-mode",
                    &[
                        (ThemePreference::System, tr!(cx, "settings.system_mode")),
                        (ThemePreference::Light, tr!(cx, "settings.light_mode")),
                        (ThemePreference::Dark, tr!(cx, "settings.dark_mode")),
                    ],
                    theme_pref,
                    move |next, _window, cx| {
                        store_appearance
                            .update(cx, |store, cx| store.set_theme_preference(next, cx));
                    },
                )),
            )
            .row(SettingRow::new(tr!(cx, "settings.light_theme")).control(
                self.render_appearance_select(
                    "settings-light-theme-select",
                    OpenAppearanceSelect::LightTheme,
                    light_theme_options,
                    light_index,
                    move |this, index, _window, cx| {
                        if let Some(theme_id) = light_theme_ids.get(index).cloned() {
                            this.store
                                .update(cx, |store, cx| store.set_light_theme_id(theme_id, cx));
                        }
                    },
                    cx,
                ),
            ))
            .row(SettingRow::new(tr!(cx, "settings.dark_theme")).control(
                self.render_appearance_select(
                    "settings-dark-theme-select",
                    OpenAppearanceSelect::DarkTheme,
                    dark_theme_options,
                    dark_index,
                    move |this, index, _window, cx| {
                        if let Some(theme_id) = dark_theme_ids.get(index).cloned() {
                            this.store
                                .update(cx, |store, cx| store.set_dark_theme_id(theme_id, cx));
                        }
                    },
                    cx,
                ),
            ))
            .row(
                SettingRow::new(tr!(cx, "settings.contrast")).control(enum_segmented_control(
                    "settings-contrast",
                    &[
                        (ThemeContrast::Default, tr!(cx, "settings.contrast_default")),
                        (ThemeContrast::Strong, tr!(cx, "settings.contrast_strong")),
                    ],
                    contrast,
                    move |next, _window, cx| {
                        store_contrast.update(cx, |store, cx| store.set_contrast(next, cx));
                    },
                )),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.language")).control(enum_segmented_control(
                    "settings-locale",
                    &[
                        (LocalePreference::System, tr!(cx, "settings.system_mode")),
                        (LocalePreference::En, SharedString::new_static("English")),
                        (LocalePreference::ZhCn, SharedString::new_static("中文")),
                    ],
                    locale_pref,
                    move |next, _window, cx| {
                        store_locale.update(cx, |store, cx| store.set_locale_preference(next, cx));
                    },
                )),
            )
            .row(
                div()
                    .debug_selector(|| "settings-accent-row".to_string())
                    .w_full()
                    .child(accent_row),
            )
            .row(SettingRow::new(tr!(cx, "settings.code_theme")).control(
                self.render_appearance_select(
                    "settings-code-theme-select",
                    OpenAppearanceSelect::CodeTheme,
                    code_theme_options,
                    code_theme_index,
                    move |this, index, _window, cx| {
                        if let Some(theme_id) = code_theme_ids.get(index) {
                            this.store
                                .update(cx, |store, cx| store.set_code_theme(theme_id, cx));
                        }
                    },
                    cx,
                ),
            ))
            .row(SettingRow::new(tr!(cx, "settings.diff_palette")).control(
                self.render_appearance_select(
                    "settings-diff-palette-select",
                    OpenAppearanceSelect::DiffPalette,
                    diff_palette_options,
                    diff_palette_index,
                    move |this, index, _window, cx| {
                        if let Some(&palette) = diff_palettes.get(index) {
                            this.store
                                .update(cx, |store, cx| store.set_diff_palette(palette, cx));
                        }
                    },
                    cx,
                ),
            ))
            .into_any_element()
    }
}

impl Render for AppearanceSettingsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(self.render_theme_section(cx))
            .child(self.custom_themes.clone())
            .child(self.typography.clone())
            .child(self.terminal_appearance.clone())
            .child(self.status_bar.clone())
    }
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
