//! Typography and chat width settings section (font pickers, font sizes, antialiasing, width).

use gpui::{
    AnyElement, AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, px,
};
use nmd_base::FieldPatch;
use nmd_i18n::{ActiveLocale, tr};
use nmd_protocol::state::{
    CHAT_FONT_SIZE_DEFAULT, CHAT_FONT_SIZE_MAX, CHAT_FONT_SIZE_MIN, CHAT_FONT_SIZE_STEP,
    ChatWidthPreference, TRANSCRIPT_FONT_SIZE_DEFAULT, TRANSCRIPT_FONT_SIZE_MAX,
    TRANSCRIPT_FONT_SIZE_MIN, TRANSCRIPT_FONT_SIZE_STEP,
};
use nmd_storage::preferences::{
    FontAntialiasing, clamp_chat_font_size, clamp_transcript_font_size,
};
use nmd_ui::{
    ActiveTheme, FontChoice, FontSelect, FontSelectEvent, FontSelectPreset, SelectAlign,
    SettingGroup, SettingRow, TextInputEvent, TextInputView, UiSize, ValueStepper,
    ui_font_display_name,
};

use super::super::ShellOverlayState;
use super::super::settings_dialog::SettingsSection;
use super::super::settings_helpers::{enum_segmented_control, observe_section_theme_and_locale};
use super::APPEARANCE_SELECT_PRIORITY;
use crate::app_state::AppState;

pub(super) enum TypographySectionEvent {
    FontSelectOpened,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontSlot {
    Ui = 0,
    Mono = 1,
    Chat = 2,
}

impl FontSlot {
    const ALL: [Self; 3] = [Self::Ui, Self::Mono, Self::Chat];

    const fn index(self) -> usize {
        self as usize
    }

    const fn select_id(self) -> &'static str {
        match self {
            Self::Ui => "settings-ui-font-family-select",
            Self::Mono => "settings-mono-font-family-select",
            Self::Chat => "settings-font-family-select",
        }
    }

    fn read_pref(self, store: &AppState) -> Option<String> {
        let prefs = store.preferences();

        match self {
            Self::Ui => prefs.ui_font_family.clone(),
            Self::Mono => prefs.mono_font_family.clone(),
            Self::Chat => prefs.chat_font_family.clone(),
        }
    }

    fn write_pref(self, store: &mut AppState, family: Option<&str>, cx: &mut Context<AppState>) {
        let patch = FieldPatch::from_option(family.map(str::to_string));

        store.update_prefs(
            |p| match self {
                Self::Ui => p.ui_font_family = patch,
                Self::Mono => p.mono_font_family = patch,
                Self::Chat => p.chat_font_family = patch,
            },
            cx,
        );
    }
}

struct FontSlotState {
    select: Entity<FontSelect>,
    preview_override: Option<FontChoice>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FontSizeSlot {
    Chat = 0,
    Transcript = 1,
}

impl FontSizeSlot {
    const ALL: [Self; 2] = [Self::Chat, Self::Transcript];

    const fn index(self) -> usize {
        self as usize
    }

    const fn bounds(self) -> (f32, f32, f32, f32) {
        match self {
            Self::Chat => (
                CHAT_FONT_SIZE_MIN,
                CHAT_FONT_SIZE_MAX,
                CHAT_FONT_SIZE_STEP,
                CHAT_FONT_SIZE_DEFAULT,
            ),
            Self::Transcript => (
                TRANSCRIPT_FONT_SIZE_MIN,
                TRANSCRIPT_FONT_SIZE_MAX,
                TRANSCRIPT_FONT_SIZE_STEP,
                TRANSCRIPT_FONT_SIZE_DEFAULT,
            ),
        }
    }

    const fn ids(self) -> (&'static str, &'static str) {
        match self {
            Self::Chat => ("settings-font-size", "settings-font-size-input"),
            Self::Transcript => (
                "settings-transcript-font-size",
                "settings-transcript-font-size-input",
            ),
        }
    }

    fn clamp(self, value: f64) -> f32 {
        match self {
            Self::Chat => clamp_chat_font_size(value),
            Self::Transcript => clamp_transcript_font_size(value),
        }
    }

    fn read_pref(self, store: &AppState) -> f32 {
        let prefs = store.preferences();

        match self {
            Self::Chat => prefs.font_size,
            Self::Transcript => prefs.transcript_font_size,
        }
    }

    fn write_pref(self, store: &mut AppState, size: f32, cx: &mut Context<AppState>) {
        store.update_prefs(
            |p| match self {
                Self::Chat => p.font_size = Some(size),
                Self::Transcript => p.transcript_font_size = Some(size),
            },
            cx,
        );
    }
}

struct FontSizeSlotState {
    input: Entity<TextInputView>,
    blur_sub: Option<Subscription>,
    last_synced: f32,
}

pub(super) struct TypographySection {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    focus_handle: FocusHandle,
    font_sizes: [FontSizeSlotState; 2],
    pending_restore_focus: bool,
    fonts: [FontSlotState; 3],
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TypographySectionEvent> for TypographySection {}

impl TypographySection {
    pub(super) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (initial_fonts, initial_sizes, default_ui_label, default_mono_label) = {
            let store_ref = store.read(cx);

            (
                FontSlot::ALL.map(|slot| slot.read_pref(store_ref)),
                FontSizeSlot::ALL.map(|slot| slot.read_pref(store_ref)),
                ui_font_display_name(store_ref.default_ui_font_family().as_ref()),
                store_ref.default_mono_font_family().clone(),
            )
        };

        let font_sizes: [FontSizeSlotState; 2] = FontSizeSlot::ALL.map(|slot| {
            let initial = initial_sizes[slot.index()];
            let (_, _, _, default) = slot.bounds();

            let input = cx.new(|cx| {
                TextInputView::new(cx)
                    .rounded_rect()
                    .height(UiSize::Sm.height())
                    .suffix("px")
                    .placeholder(format_font_size(slot, default))
                    .value(format_font_size(slot, initial))
            });

            FontSizeSlotState {
                input,
                blur_sub: None,
                last_synced: initial,
            }
        });

        let fonts: [FontSlotState; 3] = FontSlot::ALL.map(|slot| {
            let initial = initial_fonts[slot.index()].clone().map(SharedString::from);
            let ui_label = default_ui_label.clone();
            let mono_label = default_mono_label.clone();

            let select = cx.new(|cx| {
                let base = FontSelect::new(slot.select_id(), initial, cx)
                    .align(SelectAlign::Right)
                    .min_width(px(176.0))
                    .menu_width(px(284.0))
                    .priority(APPEARANCE_SELECT_PRIORITY);

                match slot {
                    FontSlot::Ui => base
                        .preset(FontSelectPreset::Ui)
                        .default_font_name(ui_label),
                    FontSlot::Mono => base
                        .preset(FontSelectPreset::Monospace)
                        .default_font_name(mono_label),
                    FontSlot::Chat => base,
                }
            });

            FontSlotState {
                select,
                preview_override: None,
            }
        });

        let mut last_data_revision = store.read(cx).settings_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            if !this.overlays.read(cx).is_settings_section_active(
                super::super::settings_dialog::SettingsSection::Appearance,
            ) {
                return;
            }

            let data_rev = store.read(cx).settings_revision();

            if data_rev == last_data_revision {
                return;
            }

            last_data_revision = data_rev;
            this.sync_from_store(&store, cx);
        });
        let mut subscriptions = vec![store_sub];

        for slot in FontSizeSlot::ALL {
            subscriptions.push(cx.subscribe(
                &font_sizes[slot.index()].input,
                move |this, _input, event, cx| match event {
                    TextInputEvent::Changed(value) => {
                        if let Some(size) = parse_live_font_size_input(slot, value) {
                            this.font_sizes[slot.index()].last_synced = size;
                            this.store
                                .update(cx, |store, cx| slot.write_pref(store, size, cx));
                        }
                    }
                    TextInputEvent::Submit(_) => this.commit_font_size_input(slot, cx),
                    TextInputEvent::Escape => {
                        this.revert_font_size_input(slot, cx);
                        this.pending_restore_focus = true;
                        cx.notify();
                    }
                },
            ));
        }

        for slot in FontSlot::ALL {
            subscriptions.push(cx.subscribe(
                &fonts[slot.index()].select,
                move |this, _picker, event: &FontSelectEvent, cx| match event {
                    FontSelectEvent::Select(family) => {
                        this.fonts[slot.index()].preview_override = None;
                        this.store.update(cx, |store, cx| {
                            slot.write_pref(store, family.as_deref(), cx)
                        });
                    }
                    FontSelectEvent::PreviewChanged(preview) => {
                        let slot_state = &mut this.fonts[slot.index()];
                        if slot_state.preview_override != *preview {
                            slot_state.preview_override = preview.clone();
                            cx.notify();
                        }
                    }
                    FontSelectEvent::OpenChanged(open) => {
                        if *open {
                            for other in FontSlot::ALL {
                                if other != slot {
                                    this.fonts[other.index()]
                                        .select
                                        .update(cx, |picker, cx| picker.close(cx));
                                }
                            }

                            cx.emit(TypographySectionEvent::FontSelectOpened);
                        }
                    }
                },
            ));
        }

        subscriptions.extend(observe_section_theme_and_locale(
            &overlays,
            SettingsSection::Appearance,
            cx,
        ));

        Self {
            store,
            overlays,
            focus_handle: cx.focus_handle(),
            font_sizes,
            pending_restore_focus: false,
            fonts,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn sync_from_store(&mut self, store: &Entity<AppState>, cx: &mut Context<Self>) {
        let (target_fonts, target_sizes) = {
            let store_ref = store.read(cx);
            (
                FontSlot::ALL.map(|slot| slot.read_pref(store_ref).map(SharedString::from)),
                FontSizeSlot::ALL.map(|slot| slot.read_pref(store_ref)),
            )
        };

        for slot in FontSizeSlot::ALL {
            let size = target_sizes[slot.index()];
            let state = &mut self.font_sizes[slot.index()];

            if (state.last_synced - size).abs() >= f32::EPSILON {
                state.last_synced = size;
                let expected = format_font_size(slot, size);

                if state.input.read(cx).text().trim() != expected {
                    state
                        .input
                        .update(cx, |input, cx| input.set_value(&expected, cx));
                }
            }
        }

        for (slot, target) in FontSlot::ALL.into_iter().zip(target_fonts) {
            self.fonts[slot.index()]
                .select
                .update(cx, |picker, cx| picker.set_selected(target, cx));
        }

        cx.notify();
    }

    #[cfg(test)]
    pub(super) fn test_handles(&self) -> TypographyTestHandles {
        TypographyTestHandles {
            ui_font_select: self.fonts[FontSlot::Ui.index()].select.clone(),
            mono_font_select: self.fonts[FontSlot::Mono.index()].select.clone(),
            chat_font_select: self.fonts[FontSlot::Chat.index()].select.clone(),
            chat_font_size_input: self.font_sizes[FontSizeSlot::Chat.index()].input.clone(),
            transcript_font_size_input: self.font_sizes[FontSizeSlot::Transcript.index()]
                .input
                .clone(),
        }
    }

    pub(super) fn close_font_selects(&mut self, cx: &mut Context<Self>) {
        for font in &self.fonts {
            font.select.update(cx, |picker, cx| picker.close(cx));
        }
    }

    pub(super) fn close_transient_popovers(&mut self, cx: &mut Context<Self>) {
        for slot in FontSizeSlot::ALL {
            self.commit_font_size_input(slot, cx);
        }

        let mut had_preview = false;

        for font in &mut self.fonts {
            font.select
                .update(cx, |picker, cx| picker.close_immediately(cx));
            had_preview |= font.preview_override.take().is_some();
        }

        if had_preview {
            cx.notify();
        }
    }

    pub(super) fn has_active_submodal(&self, cx: &gpui::App) -> bool {
        self.fonts.iter().any(|font| font.select.read(cx).is_open())
    }

    pub(super) fn dismiss_active_submodal(&mut self, cx: &mut Context<Self>) -> bool {
        for font in &mut self.fonts {
            if font.select.read(cx).is_open() {
                font.select.update(cx, |picker, cx| picker.close(cx));
                font.preview_override = None;
                cx.notify();
                return true;
            }
        }

        false
    }

    fn commit_font_size_input(&mut self, slot: FontSizeSlot, cx: &mut Context<Self>) {
        let state = &mut self.font_sizes[slot.index()];
        let raw = state.input.read(cx).text().to_string();
        let current = slot.read_pref(self.store.read(cx));
        let target = parse_raw_font_size(&raw)
            .map(|value| slot.clamp(value))
            .unwrap_or(current);
        state.last_synced = target;
        let normalized = format_font_size(slot, target);

        if state.input.read(cx).text() != normalized {
            state
                .input
                .update(cx, |input, cx| input.set_value(&normalized, cx));
        }

        if (target - current).abs() >= f32::EPSILON {
            self.store
                .update(cx, |store, cx| slot.write_pref(store, target, cx));
        }
    }

    fn revert_font_size_input(&mut self, slot: FontSizeSlot, cx: &mut Context<Self>) {
        let current = slot.read_pref(self.store.read(cx));
        let state = &mut self.font_sizes[slot.index()];
        state.last_synced = current;
        let text = format_font_size(slot, current);

        if state.input.read(cx).text() != text {
            state
                .input
                .update(cx, |input, cx| input.set_value(&text, cx));
        }
    }

    fn set_font_size_value(&mut self, slot: FontSizeSlot, target: f32, cx: &mut Context<Self>) {
        let state = &mut self.font_sizes[slot.index()];
        state.last_synced = target;
        let normalized = format_font_size(slot, target);
        state
            .input
            .update(cx, |input, cx| input.set_value(&normalized, cx));
        self.store
            .update(cx, |store, cx| slot.write_pref(store, target, cx));
    }

    fn step_font_size(&mut self, slot: FontSizeSlot, steps: i32, cx: &mut Context<Self>) {
        let current = slot.read_pref(self.store.read(cx));
        let (_, _, step, _) = slot.bounds();
        let next = slot.clamp(f64::from(current) + f64::from(steps) * f64::from(step));
        self.set_font_size_value(slot, next, cx);
    }

    fn render_font_size_stepper(
        &self,
        slot: FontSizeSlot,
        value: f32,
        cx: &Context<Self>,
    ) -> ValueStepper {
        let (min, max, _, default) = slot.bounds();
        let (stepper_id, debug_id) = slot.ids();

        ValueStepper::custom(
            stepper_id,
            div()
                .debug_selector(move || debug_id.to_string())
                .w(px(80.0))
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                    match event.keystroke.key.as_str() {
                        "up" => {
                            cx.stop_propagation();
                            this.step_font_size(slot, 1, cx);
                        }
                        "down" => {
                            cx.stop_propagation();
                            this.step_font_size(slot, -1, cx);
                        }
                        _ => {}
                    }
                }))
                .child(self.font_sizes[slot.index()].input.clone()),
        )
        .decrement_disabled(value <= min + f32::EPSILON)
        .increment_disabled(value >= max - f32::EPSILON)
        .on_decrement(cx.listener(move |this, _event, _window, cx| {
            this.step_font_size(slot, -1, cx);
        }))
        .on_increment(cx.listener(move |this, _event, _window, cx| {
            this.step_font_size(slot, 1, cx);
        }))
        .show_reset((value - default).abs() > f32::EPSILON)
        .on_reset(cx.listener(move |this, _event, _window, cx| {
            this.set_font_size_value(slot, default, cx);
        }))
    }

    fn render_typography_section(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let prefs = self.store.read(cx).preferences();
        let font_size = prefs.font_size;
        let transcript_font_size = prefs.transcript_font_size;
        let chat_width = prefs.chat_width;
        let font_antialiasing = prefs.font_antialiasing;

        let store_antialiasing = self.store.clone();
        let store_width = self.store.clone();
        let default_ui_font = self.store.read(cx).default_ui_font_family().clone();
        let default_mono_font = self.store.read(cx).default_mono_font_family().clone();

        let font_size_ctrl = self.render_font_size_stepper(FontSizeSlot::Chat, font_size, cx);
        let transcript_font_size_ctrl =
            self.render_font_size_stepper(FontSizeSlot::Transcript, transcript_font_size, cx);
        let ui_preview = &self.fonts[FontSlot::Ui.index()].preview_override;
        let mono_preview = &self.fonts[FontSlot::Mono.index()].preview_override;
        let chat_preview = &self.fonts[FontSlot::Chat.index()].preview_override;
        let is_live_preview = self
            .fonts
            .iter()
            .any(|font| font.preview_override.is_some());

        let effective_preview_font: SharedString = match chat_preview {
            Some(FontChoice::Family(family)) => family.clone(),
            Some(FontChoice::SystemDefault) => theme.ui_font_family.clone(),
            None => match ui_preview {
                Some(FontChoice::Family(family)) => family.clone(),
                Some(FontChoice::SystemDefault) => default_ui_font.clone(),
                None => theme
                    .prose_font_family
                    .clone()
                    .unwrap_or_else(|| theme.ui_font_family.clone()),
            },
        };

        let effective_mono_preview_font: SharedString = match mono_preview {
            Some(FontChoice::Family(family)) => family.clone(),
            Some(FontChoice::SystemDefault) => default_mono_font.clone(),
            None => theme.mono_font_family.clone(),
        };

        let preview_font_label: SharedString = if let Some(override_choice) = mono_preview {
            match override_choice {
                FontChoice::Family(family) => family.clone(),
                FontChoice::SystemDefault => cx.t_args(
                    "settings.font_default_with_name",
                    &[("name", default_mono_font.as_ref())],
                ),
            }
        } else if let Some(override_choice) = ui_preview {
            match override_choice {
                FontChoice::Family(family) => family.clone(),
                FontChoice::SystemDefault => {
                    let display = ui_font_display_name(default_ui_font.as_ref());
                    cx.t_args(
                        "settings.font_default_with_name",
                        &[("name", display.as_ref())],
                    )
                }
            }
        } else if let Some(override_choice) = chat_preview {
            match override_choice {
                FontChoice::Family(family) => family.clone(),
                FontChoice::SystemDefault => tr!(cx, "settings.font_system_default"),
            }
        } else {
            theme
                .prose_font_family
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
            .text_size(px(theme.typography.body_font_size))
            .line_height(px(
                theme.typography.body_font_size * theme.typography.body_line_height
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
                            .child(format!(
                                "{} px",
                                format_font_size(FontSizeSlot::Chat, font_size)
                            )),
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
                    .control(self.fonts[FontSlot::Chat.index()].select.clone()),
            )
            .child(div().px(px(16.0)).pb(px(12.0)).child(preview_box));

        SettingGroup::new()
            .title(tr!(cx, "settings.typography_group"))
            .row(
                SettingRow::new(tr!(cx, "settings.ui_font_family"))
                    .control(self.fonts[FontSlot::Ui.index()].select.clone()),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.mono_font_family"))
                    .control(self.fonts[FontSlot::Mono.index()].select.clone()),
            )
            .row(
                SettingRow::new(tr!(cx, "settings.font_antialiasing")).control(
                    enum_segmented_control(
                        "settings-font-antialiasing",
                        &[
                            (
                                FontAntialiasing::Subpixel,
                                tr!(cx, "settings.font_antialiasing_subpixel"),
                            ),
                            (
                                FontAntialiasing::Grayscale,
                                tr!(cx, "settings.font_antialiasing_grayscale"),
                            ),
                            (
                                FontAntialiasing::Off,
                                tr!(cx, "settings.font_antialiasing_off"),
                            ),
                        ],
                        font_antialiasing,
                        move |next, _window, cx| {
                            store_antialiasing.update(cx, |store, cx| {
                                store.update_prefs(|p| p.font_antialiasing = Some(next), cx);
                            });
                        },
                    ),
                ),
            )
            .row(SettingRow::new(tr!(cx, "settings.chat_font_size")).control(font_size_ctrl))
            .row(
                SettingRow::new(tr!(cx, "settings.chat_transcript_font_size"))
                    .control(transcript_font_size_ctrl),
            )
            .row(font_family_block)
            .row(
                SettingRow::new(tr!(cx, "settings.chat_width")).control(enum_segmented_control(
                    "settings-chat-width",
                    &[
                        (
                            ChatWidthPreference::Comfortable,
                            tr!(cx, "settings.chat_width_comfortable"),
                        ),
                        (
                            ChatWidthPreference::Wide,
                            tr!(cx, "settings.chat_width_wide"),
                        ),
                        (
                            ChatWidthPreference::Full,
                            tr!(cx, "settings.chat_width_full"),
                        ),
                    ],
                    chat_width,
                    move |next, _window, cx| {
                        store_width.update(cx, |store, cx| {
                            store.update_prefs(|p| p.chat_width = Some(next), cx);
                        });
                    },
                )),
            )
            .into_any_element()
    }
}

#[cfg(test)]
pub(super) struct TypographyTestHandles {
    pub(super) ui_font_select: Entity<FontSelect>,
    pub(super) mono_font_select: Entity<FontSelect>,
    pub(super) chat_font_select: Entity<FontSelect>,
    pub(super) chat_font_size_input: Entity<TextInputView>,
    pub(super) transcript_font_size_input: Entity<TextInputView>,
}

impl Render for TypographySection {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for slot in FontSizeSlot::ALL {
            if self.font_sizes[slot.index()].blur_sub.is_none() {
                let input_focus = self.font_sizes[slot.index()]
                    .input
                    .read(cx)
                    .focus_handle(cx);
                self.font_sizes[slot.index()].blur_sub =
                    Some(cx.on_blur(&input_focus, window, move |this, _window, cx| {
                        this.commit_font_size_input(slot, cx);
                    }));
            }
        }

        if self.pending_restore_focus {
            self.pending_restore_focus = false;
            window.focus(&self.focus_handle, cx);
        }

        div()
            .track_focus(&self.focus_handle)
            .child(self.render_typography_section(cx))
    }
}

fn format_font_size(slot: FontSizeSlot, size: f32) -> String {
    let clamped = slot.clamp(f64::from(size));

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

fn parse_live_font_size_input(slot: FontSizeSlot, raw: &str) -> Option<f32> {
    let stripped = strip_px_suffix(raw);

    if stripped.ends_with('.') {
        return None;
    }

    let value = parse_raw_font_size(raw)?;
    let (min, max, _, _) = slot.bounds();

    if !(f64::from(min)..=f64::from(max)).contains(&value) {
        return None;
    }

    let doubled = value * 2.0;

    if (doubled - doubled.round()).abs() > 1e-6 {
        return None;
    }

    Some(slot.clamp(value))
}
