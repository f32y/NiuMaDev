//! Terminal typography and 20-color scheme appearance cards mounted inside `AppearanceSettingsPanel`.

use std::fs;

use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, PathPromptOptions, Render, SharedString, Styled, Subscription,
    Window, div, px,
};
use nmt_protocol::terminal::{
    TERMINAL_COLOR_SCHEME_FOLLOW_APP, TERMINAL_FONT_SIZE_DEFAULT, TERMINAL_FONT_SIZE_MAX,
    TERMINAL_FONT_SIZE_MIN, TERMINAL_LINE_HEIGHT_DEFAULT, TERMINAL_LINE_HEIGHT_MAX,
    TERMINAL_LINE_HEIGHT_MIN, TERMINAL_SCHEME_NAME_MAX_LEN, TerminalColorScheme,
    TerminalColorSchemeSource, TerminalPreferencesPatch, detect_terminal_scheme_appearance,
    normalize_hex_color,
};
use nmt_protocol::terminal_theme::{
    builtin_terminal_color_schemes, create_custom_terminal_color_scheme,
    export_terminal_color_scheme_to_json, list_all_terminal_color_schemes,
    parse_terminal_color_scheme_import,
};
use nmt_protocol::theme::ThemeAppearance;
use nmt_ui::{
    ActiveTheme, Badge, Button, Disableable, FontSelect, FontSelectEvent, FontSelectPreset,
    IconButton, IconName, OVERLAY_PRIORITY_DIALOG, SegmentOption, SegmentedControl, Select,
    SelectAlign, SelectOption, SettingGroup, SettingRow, TextAreaView, TextInputView, Theme,
    ToastTone, UiLocale, UiSize, UiTone, parse_css_color, tr,
};
use uuid::Uuid;

use super::ShellOverlayState;
use crate::app_store::AppStore;
use crate::main_view::terminal_panes::resolve_terminal_color_scheme;

const TERMINAL_APPEARANCE_SELECT_PRIORITY: usize = OVERLAY_PRIORITY_DIALOG + 6;
const TERMINAL_LINE_HEIGHT_STEP: f32 = 0.05;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpenSchemeSelect {
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchemeColorField {
    Background,
    Foreground,
    CursorColor,
    SelectionBackground,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Purple,
    Cyan,
    White,
    BrightBlack,
    BrightRed,
    BrightGreen,
    BrightYellow,
    BrightBlue,
    BrightPurple,
    BrightCyan,
    BrightWhite,
}

impl SchemeColorField {
    const CORE: &[Self] = &[
        Self::Background,
        Self::Foreground,
        Self::CursorColor,
        Self::SelectionBackground,
    ];

    const NORMAL_ANSI: &[Self] = &[
        Self::Black,
        Self::Red,
        Self::Green,
        Self::Yellow,
        Self::Blue,
        Self::Purple,
        Self::Cyan,
        Self::White,
    ];

    const BRIGHT_ANSI: &[Self] = &[
        Self::BrightBlack,
        Self::BrightRed,
        Self::BrightGreen,
        Self::BrightYellow,
        Self::BrightBlue,
        Self::BrightPurple,
        Self::BrightCyan,
        Self::BrightWhite,
    ];

    const fn index(self) -> usize {
        self as usize
    }

    fn label(self, cx: &App) -> SharedString {
        match self {
            Self::Background => tr!(cx, "terminal_appearance.color_background"),
            Self::Foreground => tr!(cx, "terminal_appearance.color_foreground"),
            Self::CursorColor => tr!(cx, "terminal_appearance.color_cursor"),
            Self::SelectionBackground => tr!(cx, "terminal_appearance.color_selection"),
            Self::Black => SharedString::new_static("Black (0)"),
            Self::Red => SharedString::new_static("Red (1)"),
            Self::Green => SharedString::new_static("Green (2)"),
            Self::Yellow => SharedString::new_static("Yellow (3)"),
            Self::Blue => SharedString::new_static("Blue (4)"),
            Self::Purple => SharedString::new_static("Purple (5)"),
            Self::Cyan => SharedString::new_static("Cyan (6)"),
            Self::White => SharedString::new_static("White (7)"),
            Self::BrightBlack => SharedString::new_static("Bright Black (8)"),
            Self::BrightRed => SharedString::new_static("Bright Red (9)"),
            Self::BrightGreen => SharedString::new_static("Bright Green (10)"),
            Self::BrightYellow => SharedString::new_static("Bright Yellow (11)"),
            Self::BrightBlue => SharedString::new_static("Bright Blue (12)"),
            Self::BrightPurple => SharedString::new_static("Bright Purple (13)"),
            Self::BrightCyan => SharedString::new_static("Bright Cyan (14)"),
            Self::BrightWhite => SharedString::new_static("Bright White (15)"),
        }
    }

    fn read_from(self, scheme: &TerminalColorScheme) -> &str {
        match self {
            Self::Background => &scheme.background,
            Self::Foreground => &scheme.foreground,
            Self::CursorColor => &scheme.cursor_color,
            Self::SelectionBackground => &scheme.selection_background,
            Self::Black => &scheme.black,
            Self::Red => &scheme.red,
            Self::Green => &scheme.green,
            Self::Yellow => &scheme.yellow,
            Self::Blue => &scheme.blue,
            Self::Purple => &scheme.purple,
            Self::Cyan => &scheme.cyan,
            Self::White => &scheme.white,
            Self::BrightBlack => &scheme.bright_black,
            Self::BrightRed => &scheme.bright_red,
            Self::BrightGreen => &scheme.bright_green,
            Self::BrightYellow => &scheme.bright_yellow,
            Self::BrightBlue => &scheme.bright_blue,
            Self::BrightPurple => &scheme.bright_purple,
            Self::BrightCyan => &scheme.bright_cyan,
            Self::BrightWhite => &scheme.bright_white,
        }
    }

    fn write_to(self, scheme: &mut TerminalColorScheme, value: String) {
        match self {
            Self::Background => scheme.background = value,
            Self::Foreground => scheme.foreground = value,
            Self::CursorColor => scheme.cursor_color = value,
            Self::SelectionBackground => scheme.selection_background = value,
            Self::Black => scheme.black = value,
            Self::Red => scheme.red = value,
            Self::Green => scheme.green = value,
            Self::Yellow => scheme.yellow = value,
            Self::Blue => scheme.blue = value,
            Self::Purple => scheme.purple = value,
            Self::Cyan => scheme.cyan = value,
            Self::White => scheme.white = value,
            Self::BrightBlack => scheme.bright_black = value,
            Self::BrightRed => scheme.bright_red = value,
            Self::BrightGreen => scheme.bright_green = value,
            Self::BrightYellow => scheme.bright_yellow = value,
            Self::BrightBlue => scheme.bright_blue = value,
            Self::BrightPurple => scheme.bright_purple = value,
            Self::BrightCyan => scheme.bright_cyan = value,
            Self::BrightWhite => scheme.bright_white = value,
        }
    }
}

struct SchemeEditorState {
    editing_existing_id: Option<String>,
    name_input: Entity<TextInputView>,
    appearance: ThemeAppearance,
    color_inputs: Vec<(SchemeColorField, Entity<TextInputView>)>,
    error: Option<SharedString>,
}

impl SchemeEditorState {
    fn open(base: &TerminalColorScheme, editing_existing_id: Option<String>, cx: &mut App) -> Self {
        let initial_name = if editing_existing_id.is_some() {
            base.name.clone()
        } else {
            format!("{} Custom", base.name)
        };

        let name_input = cx.new(|cx| {
            TextInputView::new(cx)
                .rounded_rect()
                .placeholder(tr!(cx, "terminal_appearance.scheme_name_placeholder"))
                .value(initial_name)
        });

        let all_fields = SchemeColorField::CORE
            .iter()
            .chain(SchemeColorField::NORMAL_ANSI.iter())
            .chain(SchemeColorField::BRIGHT_ANSI.iter());

        let mut color_inputs = Vec::with_capacity(20);

        for &field in all_fields {
            let initial_hex = field.read_from(base).to_string();

            let input = cx.new(|cx| {
                TextInputView::new(cx)
                    .rounded_rect()
                    .height(UiSize::Sm.height())
                    .placeholder("#000000")
                    .value(initial_hex)
            });

            color_inputs.push((field, input));
        }

        Self {
            editing_existing_id,
            name_input,
            appearance: base.appearance,
            color_inputs,
            error: None,
        }
    }

    fn build_preview_scheme(
        &self,
        fallback: &TerminalColorScheme,
        cx: &App,
    ) -> TerminalColorScheme {
        let mut scheme = fallback.clone();

        scheme.appearance = self.appearance;

        for (field, input) in &self.color_inputs {
            if let Some(hex) = normalize_hex_color(input.read(cx).text()) {
                field.write_to(&mut scheme, hex);
            }
        }

        scheme
    }
}

pub(crate) struct TerminalAppearanceSection {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    font_select: Entity<FontSelect>,
    font_preview_override: Option<Option<SharedString>>,
    open_select: Option<OpenSchemeSelect>,
    import_open: bool,
    import_input: Entity<TextAreaView>,
    import_error: Option<SharedString>,
    editor: Option<SchemeEditorState>,
    _subscriptions: Vec<Subscription>,
}

impl TerminalAppearanceSection {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (initial_font, default_mono_label) = {
            let store_ref = store.read(cx);

            (
                store_ref.preferences().terminal.font_family.clone(),
                store_ref.default_mono_font_family().clone(),
            )
        };

        let font_select = cx.new(|cx| {
            FontSelect::new(
                "settings-terminal-font-family-select",
                initial_font.map(SharedString::from),
                cx,
            )
            .preset(FontSelectPreset::Monospace)
            .default_font_name(default_mono_label)
            .align(SelectAlign::Right)
            .min_width(px(176.0))
            .menu_width(px(284.0))
            .priority(TERMINAL_APPEARANCE_SELECT_PRIORITY)
        });

        let import_input = cx.new(|cx| {
            TextAreaView::new(cx)
                .min_lines(5)
                .max_lines(10)
                .placeholder(tr!(cx, "terminal_appearance.import_placeholder"))
        });

        let store_sub = cx.observe(&store, |this, store, cx| {
            let target_font = store
                .read(cx)
                .preferences()
                .terminal
                .font_family
                .clone()
                .map(SharedString::from);

            this.font_select.update(cx, |picker, cx| {
                picker.set_selected(target_font, cx);
            });

            cx.notify();
        });

        let font_sub = cx.subscribe(
            &font_select,
            |this, _picker, event: &FontSelectEvent, cx| match event {
                FontSelectEvent::Select(family) => {
                    this.font_preview_override = None;

                    let next = family.as_ref().map(ToString::to_string);

                    this.store.update(cx, |store, cx| {
                        store.patch_terminal_preferences(
                            TerminalPreferencesPatch {
                                font_family: Some(next),
                                ..TerminalPreferencesPatch::default()
                            },
                            cx,
                        );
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
            font_select,
            font_preview_override: None,
            open_select: None,
            import_open: false,
            import_input,
            import_error: None,
            editor: None,
            _subscriptions: vec![store_sub, font_sub, theme_sub, locale_sub],
        }
    }

    pub fn has_active_submodal(&self, cx: &App) -> bool {
        self.open_select.is_some()
            || self.font_select.read(cx).is_open()
            || self.import_open
            || self.editor.is_some()
    }

    pub fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        if self.font_select.read(cx).is_open() {
            self.font_select.update(cx, |picker, cx| picker.close(cx));

            return true;
        }

        if self.open_select.take().is_some() {
            cx.notify();

            return true;
        }

        if self.editor.take().is_some() {
            cx.notify();

            return true;
        }

        if self.import_open {
            self.import_open = false;
            self.import_error = None;

            cx.notify();

            return true;
        }

        false
    }

    pub fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        if self.font_select.read(cx).is_open() {
            self.font_select.update(cx, |picker, cx| picker.close(cx));
        }

        if self.open_select.take().is_some() {
            cx.notify();
        }
    }

    fn step_font_size(&mut self, delta: i8, cx: &mut Context<Self>) {
        let current = self.store.read(cx).preferences().terminal.font_size;

        let next = (i16::from(current) + i16::from(delta)).clamp(
            i16::from(TERMINAL_FONT_SIZE_MIN),
            i16::from(TERMINAL_FONT_SIZE_MAX),
        ) as u8;

        if next != current {
            self.store.update(cx, |store, cx| {
                store.patch_terminal_preferences(
                    TerminalPreferencesPatch {
                        font_size: Some(next),
                        ..TerminalPreferencesPatch::default()
                    },
                    cx,
                );
            });
        }
    }

    fn step_line_height(&mut self, delta: f32, cx: &mut Context<Self>) {
        let current = self.store.read(cx).preferences().terminal.line_height;

        let stepped =
            ((current + delta) / TERMINAL_LINE_HEIGHT_STEP).round() * TERMINAL_LINE_HEIGHT_STEP;

        let clamped = stepped.clamp(TERMINAL_LINE_HEIGHT_MIN, TERMINAL_LINE_HEIGHT_MAX);

        if (clamped - current).abs() >= 0.005 {
            self.store.update(cx, |store, cx| {
                store.patch_terminal_preferences(
                    TerminalPreferencesPatch {
                        line_height: Some(clamped),
                        ..TerminalPreferencesPatch::default()
                    },
                    cx,
                );
            });
        }
    }

    fn active_preview_scheme(&self, cx: &App) -> TerminalColorScheme {
        let ui_theme = cx.theme();
        let store_ref = self.store.read(cx);

        if let Some(resolved) = resolve_terminal_color_scheme(store_ref, None, ui_theme.appearance)
        {
            return resolved;
        }

        builtin_terminal_color_schemes()
            .iter()
            .find(|scheme| scheme.appearance == ui_theme.appearance)
            .cloned()
            .unwrap_or_else(|| builtin_terminal_color_schemes()[0].clone())
    }

    fn open_new_scheme_editor(&mut self, cx: &mut Context<Self>) {
        let base = self.active_preview_scheme(cx);

        self.import_open = false;
        self.open_select = None;
        self.editor = Some(SchemeEditorState::open(&base, None, cx));

        cx.notify();
    }

    fn open_edit_scheme_editor(&mut self, scheme: &TerminalColorScheme, cx: &mut Context<Self>) {
        self.import_open = false;
        self.open_select = None;
        self.editor = Some(SchemeEditorState::open(scheme, Some(scheme.id.clone()), cx));

        cx.notify();
    }

    fn save_scheme_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };

        let raw_name = editor.name_input.read(cx).text().trim().to_string();

        let name: String = if raw_name.is_empty() {
            "Custom Terminal Theme".to_string()
        } else {
            raw_name
                .chars()
                .take(TERMINAL_SCHEME_NAME_MAX_LEN)
                .collect()
        };

        let base = builtin_terminal_color_schemes()[0].clone();

        let id = editor
            .editing_existing_id
            .clone()
            .unwrap_or_else(|| format!("custom-scheme-{}", Uuid::new_v4()));

        let mut scheme = create_custom_terminal_color_scheme(&base, id, &name);

        for (field, input) in &editor.color_inputs {
            let Some(hex) = normalize_hex_color(input.read(cx).text()) else {
                editor.error = Some(tr!(cx, "terminal_appearance.invalid_hex_error"));

                cx.notify();

                return;
            };

            field.write_to(&mut scheme, hex);
        }

        scheme.appearance = editor.appearance;
        scheme.source = TerminalColorSchemeSource::Custom;

        let mut schemes = self
            .store
            .read(cx)
            .preferences()
            .terminal
            .color_schemes
            .clone();

        if let Some(slot) = schemes.iter_mut().find(|existing| existing.id == scheme.id) {
            *slot = scheme.clone();
        } else {
            schemes.push(scheme.clone());
        }

        let (light_patch, dark_patch) = if editor.editing_existing_id.is_none() {
            match scheme.appearance {
                ThemeAppearance::Light => (Some(scheme.id.clone()), None),
                ThemeAppearance::Dark => (None, Some(scheme.id.clone())),
            }
        } else {
            (None, None)
        };

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    color_schemes: Some(schemes),
                    light_scheme_id: light_patch,
                    dark_scheme_id: dark_patch,
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
        });

        let saved_name = scheme.name;

        self.editor = None;

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Success,
                tr!(
                    cx,
                    "terminal_appearance.saved_toast",
                    name = saved_name.as_str()
                ),
                None,
                cx,
            );
        });

        cx.notify();
    }

    fn delete_custom_scheme(
        &mut self,
        scheme_id: String,
        scheme_name: String,
        cx: &mut Context<Self>,
    ) {
        let (mut schemes, light_id, dark_id, mut profiles) = {
            let prefs = &self.store.read(cx).preferences().terminal;

            (
                prefs.color_schemes.clone(),
                prefs.light_scheme_id.clone(),
                prefs.dark_scheme_id.clone(),
                prefs.profiles.clone(),
            )
        };

        schemes.retain(|scheme| scheme.id != scheme_id);

        let light_patch =
            (light_id == scheme_id).then(|| TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string());

        let dark_patch =
            (dark_id == scheme_id).then(|| TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string());

        let mut profiles_changed = false;

        for profile in &mut profiles {
            if profile.color_scheme_id.as_deref() == Some(scheme_id.as_str()) {
                profile.color_scheme_id = None;
                profiles_changed = true;
            }
        }

        self.store.update(cx, |store, cx| {
            store.patch_terminal_preferences(
                TerminalPreferencesPatch {
                    color_schemes: Some(schemes),
                    light_scheme_id: light_patch,
                    dark_scheme_id: dark_patch,
                    profiles: profiles_changed.then_some(profiles),
                    ..TerminalPreferencesPatch::default()
                },
                cx,
            );
        });

        if self
            .editor
            .as_ref()
            .and_then(|e| e.editing_existing_id.as_deref())
            == Some(scheme_id.as_str())
        {
            self.editor = None;
        }

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Info,
                tr!(
                    cx,
                    "terminal_appearance.deleted_toast",
                    name = scheme_name.as_str()
                ),
                None,
                cx,
            );
        });

        cx.notify();
    }

    fn export_scheme_to_clipboard(&self, scheme: &TerminalColorScheme, cx: &mut Context<Self>) {
        let json = export_terminal_color_scheme_to_json(scheme);

        cx.write_to_clipboard(ClipboardItem::new_string(json));

        let name = scheme.name.clone();

        self.overlays.update(cx, |overlays, cx| {
            overlays.push_toast(
                ToastTone::Success,
                tr!(
                    cx,
                    "terminal_appearance.export_copied_toast",
                    name = name.as_str()
                ),
                None,
                cx,
            );
        });
    }

    fn apply_import_text(
        &mut self,
        raw: &str,
        fallback_name: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        match parse_terminal_color_scheme_import(raw, fallback_name, || {
            format!("imported-{}", Uuid::new_v4())
        }) {
            Ok(imported) => {
                let count = imported.schemes.len();

                let mut schemes = self
                    .store
                    .read(cx)
                    .preferences()
                    .terminal
                    .color_schemes
                    .clone();

                let mut last_light = None;
                let mut last_dark = None;

                for scheme in imported.schemes {
                    match scheme.appearance {
                        ThemeAppearance::Light => last_light = Some(scheme.id.clone()),
                        ThemeAppearance::Dark => last_dark = Some(scheme.id.clone()),
                    }

                    schemes.push(scheme);
                }

                self.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            color_schemes: Some(schemes),
                            light_scheme_id: last_light,
                            dark_scheme_id: last_dark,
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });

                self.import_open = false;
                self.import_error = None;

                self.import_input = cx.new(|cx| {
                    TextAreaView::new(cx)
                        .min_lines(5)
                        .max_lines(10)
                        .placeholder(tr!(cx, "terminal_appearance.import_placeholder"))
                });

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(
                            cx,
                            "terminal_appearance.import_success_toast",
                            count = count
                        ),
                        None,
                        cx,
                    );
                });

                cx.notify();
            }
            Err(err) => {
                self.import_error = Some(SharedString::from(err.to_string()));

                cx.notify();
            }
        }
    }

    fn pick_import_file(&self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!(cx, "terminal_appearance.import_scheme")),
            file_types: Vec::new(),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };

            let Some(path) = paths.into_iter().next() else {
                return;
            };

            let fallback = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string);

            let read_res = cx
                .background_executor()
                .spawn(async move { fs::read_to_string(&path) })
                .await;

            let _ = this.update(cx, |this, cx| match read_res {
                Ok(content) => this.apply_import_text(&content, fallback.as_deref(), cx),
                Err(err) => {
                    this.import_error = Some(SharedString::from(err.to_string()));

                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn render_font_card(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let store_ref = self.store.read(cx);
        let prefs = &store_ref.preferences().terminal;
        let font_size = prefs.font_size;
        let line_height = prefs.line_height;
        let default_mono = store_ref.default_mono_font_family().clone();

        let effective_font: SharedString = match &self.font_preview_override {
            Some(Some(family)) => family.clone(),
            Some(None) => default_mono,
            None => prefs
                .font_family
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(|name| SharedString::from(name.to_string()))
                .unwrap_or(default_mono),
        };

        let mut size_ctrl = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                IconButton::new("settings-terminal-font-dec", IconName::Minus)
                    .size(UiSize::Sm)
                    .outline()
                    .disabled(font_size <= TERMINAL_FONT_SIZE_MIN)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.step_font_size(-1, cx);
                    })),
            )
            .child(
                div()
                    .w(px(54.0))
                    .text_center()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(format!("{font_size} px")),
            )
            .child(
                IconButton::new("settings-terminal-font-inc", IconName::Plus)
                    .size(UiSize::Sm)
                    .outline()
                    .disabled(font_size >= TERMINAL_FONT_SIZE_MAX)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.step_font_size(1, cx);
                    })),
            );

        if font_size != TERMINAL_FONT_SIZE_DEFAULT {
            size_ctrl = size_ctrl.child(
                IconButton::new("settings-terminal-font-reset", IconName::RotateCcw)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.store.update(cx, |store, cx| {
                            store.patch_terminal_preferences(
                                TerminalPreferencesPatch {
                                    font_size: Some(TERMINAL_FONT_SIZE_DEFAULT),
                                    ..TerminalPreferencesPatch::default()
                                },
                                cx,
                            );
                        });
                    })),
            );
        }

        let mut lh_ctrl = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                IconButton::new("settings-terminal-lh-dec", IconName::Minus)
                    .size(UiSize::Sm)
                    .outline()
                    .disabled(line_height <= TERMINAL_LINE_HEIGHT_MIN + 0.005)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.step_line_height(-TERMINAL_LINE_HEIGHT_STEP, cx);
                    })),
            )
            .child(
                div()
                    .w(px(54.0))
                    .text_center()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_primary)
                    .child(format!("{line_height:.2}")),
            )
            .child(
                IconButton::new("settings-terminal-lh-inc", IconName::Plus)
                    .size(UiSize::Sm)
                    .outline()
                    .disabled(line_height >= TERMINAL_LINE_HEIGHT_MAX - 0.005)
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.step_line_height(TERMINAL_LINE_HEIGHT_STEP, cx);
                    })),
            );

        if (line_height - TERMINAL_LINE_HEIGHT_DEFAULT).abs() > 0.005 {
            lh_ctrl = lh_ctrl.child(
                IconButton::new("settings-terminal-lh-reset", IconName::RotateCcw)
                    .size(UiSize::Sm)
                    .ghost()
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.store.update(cx, |store, cx| {
                            store.patch_terminal_preferences(
                                TerminalPreferencesPatch {
                                    line_height: Some(TERMINAL_LINE_HEIGHT_DEFAULT),
                                    ..TerminalPreferencesPatch::default()
                                },
                                cx,
                            );
                        });
                    })),
            );
        }

        let preview = div()
            .w_full()
            .px(px(12.0))
            .py(px(9.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(if self.font_preview_override.is_some() {
                theme.accent_border
            } else {
                theme.border_subtle
            })
            .bg(theme.bg_code)
            .font_family(effective_font)
            .text_size(px(f32::from(font_size)))
            .line_height(px(f32::from(font_size) * line_height))
            .text_color(theme.fg_primary)
            .child(tr!(cx, "terminal_appearance.font_preview_sample"));

        SettingGroup::new()
            .title(tr!(cx, "terminal_appearance.font_group"))
            .row(
                SettingRow::new(tr!(cx, "terminal_appearance.font_family"))
                    .description(tr!(cx, "terminal_appearance.font_family_desc"))
                    .control(self.font_select.clone()),
            )
            .row(
                SettingRow::new(tr!(cx, "terminal_appearance.font_size"))
                    .description(tr!(cx, "terminal_appearance.font_size_desc"))
                    .control(size_ctrl),
            )
            .row(
                SettingRow::new(tr!(cx, "terminal_appearance.line_height"))
                    .description(tr!(cx, "terminal_appearance.line_height_desc"))
                    .control(lh_ctrl),
            )
            .row(div().px(px(16.0)).pb(px(12.0)).child(preview))
            .into_any_element()
    }

    fn render_mock_terminal_preview(
        &self,
        scheme: &TerminalColorScheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let prefs = &self.store.read(cx).preferences().terminal;

        let mono_font = prefs
            .font_family
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(|n| SharedString::from(n.to_string()))
            .unwrap_or_else(|| self.store.read(cx).default_mono_font_family().clone());

        let bg = parse_css_color(&scheme.background).unwrap_or(theme.bg_canvas);
        let fg = parse_css_color(&scheme.foreground).unwrap_or(theme.fg_primary);
        let cursor = parse_css_color(&scheme.cursor_color).unwrap_or(theme.accent);
        let selection = parse_css_color(&scheme.selection_background).unwrap_or(theme.accent_soft);
        let green = parse_css_color(&scheme.green).unwrap_or(theme.ok);
        let red = parse_css_color(&scheme.red).unwrap_or(theme.danger);
        let blue = parse_css_color(&scheme.blue).unwrap_or(theme.accent);
        let yellow = parse_css_color(&scheme.yellow).unwrap_or(theme.warn);
        let cyan = parse_css_color(&scheme.cyan).unwrap_or(theme.accent);
        let purple = parse_css_color(&scheme.purple).unwrap_or(theme.accent);

        let mut swatch_bar = div().flex().items_center().gap(px(4.0));

        for color in [bg, fg, green, red, blue, yellow, cyan, purple] {
            swatch_bar = swatch_bar.child(
                div()
                    .size(px(10.0))
                    .rounded(px(3.0))
                    .border_1()
                    .border_color(fg.opacity(0.22))
                    .bg(color),
            );
        }

        div()
            .w_full()
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(bg)
            .px(px(14.0))
            .py(px(11.0))
            .flex()
            .flex_col()
            .gap(px(5.0))
            .font_family(mono_font)
            .text_size(px(12.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pb(px(4.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(fg.opacity(0.8))
                            .child(scheme.name.clone()),
                    )
                    .child(swatch_bar),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().text_color(blue).child("~/niumaterm"))
                    .child(div().text_color(purple).child("main"))
                    .child(div().text_color(fg).child("$ cargo test --locked")),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().text_color(green).child("ok"))
                    .child(div().text_color(fg).child("nmt_terminal::ghostty"))
                    .child(
                        div()
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .bg(selection)
                            .text_color(fg)
                            .child("selected"),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().text_color(yellow).child("warn"))
                    .child(div().text_color(cyan).child("0.04s"))
                    .child(div().text_color(red).child("0 failed"))
                    .child(div().w(px(7.0)).h(px(13.0)).rounded(px(1.0)).bg(cursor)),
            )
            .into_any_element()
    }

    fn render_schemes_card(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let prefs = self.store.read(cx).preferences().terminal.clone();
        let all_schemes = list_all_terminal_color_schemes(&prefs.color_schemes);

        let mut scheme_ids = vec![TERMINAL_COLOR_SCHEME_FOLLOW_APP.to_string()];

        let mut light_options = vec![
            SelectOption::new(tr!(cx, "terminal_appearance.follow_app_theme"))
                .leading_split_color(theme.bg_canvas, theme.fg_primary),
        ];

        let mut dark_options = vec![
            SelectOption::new(tr!(cx, "terminal_appearance.follow_app_theme"))
                .leading_split_color(theme.bg_canvas, theme.fg_primary),
        ];

        for scheme in &all_schemes {
            let bg = parse_css_color(&scheme.background).unwrap_or(theme.bg_canvas);
            let fg = parse_css_color(&scheme.foreground).unwrap_or(theme.fg_primary);

            scheme_ids.push(scheme.id.clone());

            light_options.push(SelectOption::new(scheme.name.clone()).leading_split_color(bg, fg));

            dark_options.push(SelectOption::new(scheme.name.clone()).leading_split_color(bg, fg));
        }

        let light_index = scheme_ids
            .iter()
            .position(|id| id == &prefs.light_scheme_id)
            .unwrap_or(0);

        let dark_index = scheme_ids
            .iter()
            .position(|id| id == &prefs.dark_scheme_id)
            .unwrap_or(0);

        let light_ids = scheme_ids.clone();
        let dark_ids = scheme_ids;

        let light_select = Select::new(
            "settings-terminal-light-scheme",
            light_options,
            light_index,
            self.open_select == Some(OpenSchemeSelect::Light),
        )
        .align(SelectAlign::Right)
        .min_width(px(196.0))
        .priority(TERMINAL_APPEARANCE_SELECT_PRIORITY)
        .on_open_change(cx.listener(|this, open: &bool, _window, cx| {
            this.open_select = (*open).then_some(OpenSchemeSelect::Light);

            cx.notify();
        }))
        .on_select(cx.listener(move |this, idx: &usize, _window, cx| {
            if let Some(id) = light_ids.get(*idx).cloned() {
                this.open_select = None;

                this.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            light_scheme_id: Some(id),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
        }));

        let dark_select = Select::new(
            "settings-terminal-dark-scheme",
            dark_options,
            dark_index,
            self.open_select == Some(OpenSchemeSelect::Dark),
        )
        .align(SelectAlign::Right)
        .min_width(px(196.0))
        .priority(TERMINAL_APPEARANCE_SELECT_PRIORITY)
        .on_open_change(cx.listener(|this, open: &bool, _window, cx| {
            this.open_select = (*open).then_some(OpenSchemeSelect::Dark);

            cx.notify();
        }))
        .on_select(cx.listener(move |this, idx: &usize, _window, cx| {
            if let Some(id) = dark_ids.get(*idx).cloned() {
                this.open_select = None;

                this.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            dark_scheme_id: Some(id),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
        }));

        let active_scheme = self.active_preview_scheme(cx);
        let export_active = active_scheme.clone();

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .px(px(16.0))
            .py(px(12.0))
            .child(self.render_mock_terminal_preview(&active_scheme, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(
                        Button::new(
                            "terminal-scheme-customize",
                            tr!(cx, "terminal_appearance.customize_scheme"),
                        )
                        .size(UiSize::Xs)
                        .primary()
                        .icon(IconName::Palette)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.open_new_scheme_editor(cx);
                        })),
                    )
                    .child(
                        Button::new(
                            "terminal-scheme-import",
                            tr!(cx, "terminal_appearance.import_scheme"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Upload)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.editor = None;
                            this.import_open = !this.import_open;
                            this.import_error = None;

                            cx.notify();
                        })),
                    )
                    .child(
                        Button::new(
                            "terminal-scheme-export-active",
                            tr!(cx, "terminal_appearance.export_scheme"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::Download)
                        .on_click(cx.listener(
                            move |this, _ev, _window, cx| {
                                this.export_scheme_to_clipboard(&export_active, cx);
                            },
                        )),
                    ),
            );

        if self.import_open {
            let mut import_box = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_frame)
                .child(self.import_input.clone());

            if let Some(err) = &self.import_error {
                import_box = import_box.child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.danger)
                        .child(err.clone()),
                );
            }

            import_box = import_box.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        Button::new(
                            "terminal-scheme-import-file",
                            tr!(cx, "terminal_appearance.import_file"),
                        )
                        .size(UiSize::Xs)
                        .secondary()
                        .icon(IconName::FolderOpen)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.pick_import_file(cx);
                        })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Button::new(
                                    "terminal-scheme-import-cancel",
                                    tr!(cx, "common.cancel"),
                                )
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.import_open = false;
                                        this.import_error = None;

                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new(
                                    "terminal-scheme-import-apply",
                                    tr!(cx, "terminal_appearance.import_apply"),
                                )
                                .size(UiSize::Xs)
                                .primary()
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        let text = this.import_input.read(cx).text().to_string();

                                        this.apply_import_text(&text, None, cx);
                                    },
                                )),
                            ),
                    ),
            );

            body = body.child(import_box);
        }

        if let Some(editor) = &self.editor {
            body = body.child(self.render_scheme_editor(editor, &active_scheme, cx));
        }

        body = body.child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_secondary)
                .child(tr!(cx, "terminal_appearance.custom_schemes_heading")),
        );

        if prefs.color_schemes.is_empty() {
            body = body.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted)
                    .child(tr!(cx, "terminal_appearance.custom_schemes_empty")),
            );
        } else {
            let mut chips = div().flex().items_center().flex_wrap().gap(px(8.0));

            for (idx, custom) in prefs.color_schemes.iter().enumerate() {
                let bg = parse_css_color(&custom.background).unwrap_or(theme.bg_canvas);
                let fg = parse_css_color(&custom.foreground).unwrap_or(theme.fg_primary);
                let accent = parse_css_color(&custom.green).unwrap_or(theme.ok);
                let red = parse_css_color(&custom.red).unwrap_or(theme.danger);
                let scheme_edit = custom.clone();
                let scheme_export = custom.clone();
                let scheme_id_del = custom.id.clone();
                let scheme_name_del = custom.name.clone();

                chips = chips.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .pl(px(8.0))
                        .pr(px(4.0))
                        .py(px(4.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_control)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(2.0))
                                .child(div().size(px(8.0)).rounded(px(2.0)).bg(bg))
                                .child(div().size(px(8.0)).rounded(px(2.0)).bg(fg))
                                .child(div().size(px(8.0)).rounded(px(2.0)).bg(accent))
                                .child(div().size(px(8.0)).rounded(px(2.0)).bg(red)),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(custom.name.clone()),
                        )
                        .child(
                            IconButton::new(("terminal-scheme-edit", idx), IconName::Pencil)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    this.open_edit_scheme_editor(&scheme_edit, cx);
                                })),
                        )
                        .child(
                            IconButton::new(("terminal-scheme-export", idx), IconName::Download)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    this.export_scheme_to_clipboard(&scheme_export, cx);
                                })),
                        )
                        .child(
                            IconButton::new(("terminal-scheme-delete", idx), IconName::X)
                                .size(UiSize::Xs)
                                .ghost()
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    this.delete_custom_scheme(
                                        scheme_id_del.clone(),
                                        scheme_name_del.clone(),
                                        cx,
                                    );
                                })),
                        ),
                );
            }

            body = body.child(chips);
        }

        SettingGroup::new()
            .title(tr!(cx, "terminal_appearance.schemes_group"))
            .subtitle(tr!(cx, "terminal_appearance.schemes_desc"))
            .row(
                SettingRow::new(tr!(cx, "terminal_appearance.light_scheme"))
                    .description(tr!(cx, "terminal_appearance.light_scheme_desc"))
                    .control(light_select),
            )
            .row(
                SettingRow::new(tr!(cx, "terminal_appearance.dark_scheme"))
                    .description(tr!(cx, "terminal_appearance.dark_scheme_desc"))
                    .control(dark_select),
            )
            .row(body)
            .into_any_element()
    }

    fn render_scheme_editor(
        &self,
        editor: &SchemeEditorState,
        fallback: &TerminalColorScheme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let preview_scheme = editor.build_preview_scheme(fallback, cx);
        let appearance_idx = usize::from(editor.appearance == ThemeAppearance::Dark);

        let title = if editor.editing_existing_id.is_some() {
            tr!(cx, "terminal_appearance.editor_title_edit")
        } else {
            tr!(cx, "terminal_appearance.editor_title_new")
        };

        let render_grid = |heading: SharedString,
                           fields: &[SchemeColorField],
                           cx: &Context<Self>| {
            let mut grid = div().flex().flex_wrap().gap(px(8.0)).w_full();

            for &field in fields {
                if let Some((_, input)) = editor.color_inputs.iter().find(|(f, _)| *f == field) {
                    let raw_hex = input.read(cx).text().to_string();
                    let swatch = parse_css_color(&raw_hex).unwrap_or(theme.bg_control);
                    let valid = normalize_hex_color(&raw_hex).is_some();

                    grid = grid.child(
                        div()
                            .w(px(190.0))
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(if valid { theme.fg_muted } else { theme.danger })
                                    .child(field.label(cx)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .size(px(20.0))
                                            .flex_shrink_0()
                                            .rounded(px(5.0))
                                            .border_1()
                                            .border_color(theme.border_strong)
                                            .bg(swatch),
                                    )
                                    .child(div().flex_1().min_w_0().child(input.clone())),
                            ),
                    );
                }
            }

            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_secondary)
                        .child(heading),
                )
                .child(grid)
        };

        let bg_hex = editor
            .color_inputs
            .get(SchemeColorField::Background.index())
            .map(|(_, input)| input.read(cx).text().to_string())
            .unwrap_or_default();

        let auto_appearance =
            normalize_hex_color(&bg_hex).map(|hex| detect_terminal_scheme_appearance(&hex));

        let mut box_el = div()
            .debug_selector(|| "terminal-scheme-editor".to_string())
            .flex()
            .flex_col()
            .gap(px(12.0))
            .p(px(14.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.accent_border)
            .bg(theme.bg_frame)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(title),
                    )
                    .child(
                        Badge::new(if auto_appearance == Some(ThemeAppearance::Light) {
                            tr!(cx, "settings.light_mode")
                        } else {
                            tr!(cx, "settings.dark_mode")
                        })
                        .tone(UiTone::Neutral),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(div().flex_1().min_w_0().child(editor.name_input.clone()))
                    .child(
                        SegmentedControl::new(
                            "terminal-scheme-editor-appearance",
                            vec![
                                SegmentOption::text(tr!(cx, "settings.light_mode")),
                                SegmentOption::text(tr!(cx, "settings.dark_mode")),
                            ],
                            appearance_idx,
                        )
                        .on_select(cx.listener(
                            |this, &idx, _window, cx| {
                                if let Some(ed) = this.editor.as_mut() {
                                    ed.appearance = if idx == 0 {
                                        ThemeAppearance::Light
                                    } else {
                                        ThemeAppearance::Dark
                                    };

                                    cx.notify();
                                }
                            },
                        )),
                    ),
            )
            .child(self.render_mock_terminal_preview(&preview_scheme, cx))
            .child(render_grid(
                tr!(cx, "terminal_appearance.core_colors"),
                SchemeColorField::CORE,
                cx,
            ))
            .child(render_grid(
                tr!(cx, "terminal_appearance.normal_ansi"),
                SchemeColorField::NORMAL_ANSI,
                cx,
            ))
            .child(render_grid(
                tr!(cx, "terminal_appearance.bright_ansi"),
                SchemeColorField::BRIGHT_ANSI,
                cx,
            ));

        if let Some(err) = &editor.error {
            box_el = box_el.child(
                div()
                    .text_size(px(12.0))
                    .text_color(theme.danger)
                    .child(err.clone()),
            );
        }

        box_el
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        Button::new("terminal-scheme-editor-cancel", tr!(cx, "common.cancel"))
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.editor = None;

                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(
                            "terminal-scheme-editor-save",
                            tr!(cx, "terminal_appearance.save_scheme"),
                        )
                        .size(UiSize::Xs)
                        .primary()
                        .icon(IconName::Check)
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.save_scheme_editor(cx);
                        })),
                    ),
            )
            .into_any_element()
    }
}

impl Render for TerminalAppearanceSection {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .child(self.render_font_card(cx))
            .child(self.render_schemes_card(cx))
    }
}
