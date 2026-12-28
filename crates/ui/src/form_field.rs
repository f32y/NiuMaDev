//! Reusable declarative form primitives: labeled fields, masked secret inputs, and path inputs.

use gpui::{
    AnyElement, App, ClickEvent, Context, ElementId, Entity, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

use crate::assets::IconName;
use crate::button::{Button, IconButton};
use crate::styled_ext::{
    Disableable, Selectable, StyledExt, UiSize, center_box, h_stack, text_el, v_flex,
};
use crate::text_input::TextInputView;
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Vertical form field pairing a medium-weight label, optional description, control, and error line.
#[derive(IntoElement)]
pub struct FormField {
    label: SharedString,
    description: Option<SharedString>,
    control: AnyElement,
    error: Option<SharedString>,
    compact: bool,
    debug_selector: Option<&'static str>,
}

impl FormField {
    pub fn new(label: impl Into<SharedString>, control: impl IntoElement) -> Self {
        Self {
            label: label.into(),
            description: None,
            control: control.into_any_element(),
            error: None,
            compact: false,
            debug_selector: None,
        }
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.debug_selector = Some(selector);
        self
    }
}

impl RenderOnce for FormField {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let gap = if self.compact { px(3.0) } else { px(5.0) };
        let mut field = v_flex().gap(gap).w_full();

        if let Some(selector) = self.debug_selector {
            field = field.debug_selector(move || selector.to_string());
        }

        let label_el = if self.compact {
            text_el(11.0, theme.fg_muted, self.label)
        } else {
            text_el(12.0, theme.fg_primary, self.label).font_weight(FontWeight::MEDIUM)
        };

        field = field.child(label_el);

        if let Some(description) = self.description {
            field = field.child(text_el(11.5, theme.fg_muted, description));
        }

        field = field.child(self.control);

        if let Some(error) = self.error {
            field = field.child(text_el(11.5, theme.danger, error));
        }

        field
    }
}

/// Horizontal secret input row combining a masked `TextInputView` with optional reveal and clear actions.
#[derive(IntoElement)]
pub struct SecretInputField {
    input: Entity<TextInputView>,
    debug_selector: Option<&'static str>,
    reveal: Option<(ElementId, bool, ClickHandler)>,
    clear: Option<(ElementId, SharedString, ClickHandler)>,
}

impl SecretInputField {
    pub fn new(input: Entity<TextInputView>) -> Self {
        Self {
            input,
            debug_selector: None,
            reveal: None,
            clear: None,
        }
    }

    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.debug_selector = Some(selector);
        self
    }

    pub fn reveal_toggle(
        mut self,
        id: impl Into<ElementId>,
        revealed: bool,
        on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.reveal = Some((id.into(), revealed, Box::new(on_toggle)));
        self
    }

    pub fn clear_action(
        mut self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        on_clear: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.clear = Some((id.into(), label.into(), Box::new(on_clear)));
        self
    }
}

impl RenderOnce for SecretInputField {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut input_slot = div().flex_min_w_0().child(self.input);

        if let Some(selector) = self.debug_selector {
            input_slot = input_slot.debug_selector(move || selector.to_string());
        }

        let mut row = h_stack(6.0).w_full().child(input_slot);

        if let Some((id, revealed, on_toggle)) = self.reveal {
            row = row.child(
                IconButton::new(
                    id,
                    if revealed {
                        IconName::EyeOff
                    } else {
                        IconName::Eye
                    },
                )
                .size(UiSize::Sm)
                .ghost()
                .on_click(move |event, window, cx| on_toggle(event, window, cx)),
            );
        }

        if let Some((id, label, on_clear)) = self.clear {
            row = row.child(
                Button::new(id, label)
                    .size(UiSize::Sm)
                    .secondary()
                    .on_click(move |event, window, cx| on_clear(event, window, cx)),
            );
        }

        row
    }
}

/// Horizontal path input combining a `TextInputView` with an optional browse button.
#[derive(IntoElement)]
pub struct PathInputField {
    input: Entity<TextInputView>,
    browse: Option<(ElementId, SharedString, bool, ClickHandler)>,
    browse_icon: Option<IconName>,
    button_size: UiSize,
    debug_selector: Option<&'static str>,
}

impl PathInputField {
    pub fn new(input: Entity<TextInputView>) -> Self {
        Self {
            input,
            browse: None,
            browse_icon: None,
            button_size: UiSize::Sm,
            debug_selector: None,
        }
    }

    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.debug_selector = Some(selector);
        self
    }

    pub fn browse_icon(mut self, icon: IconName) -> Self {
        self.browse_icon = Some(icon);
        self
    }

    pub fn button_size(mut self, size: UiSize) -> Self {
        self.button_size = size;
        self
    }

    pub fn browse_action(
        mut self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        disabled: bool,
        on_browse: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.browse = Some((id.into(), label.into(), disabled, Box::new(on_browse)));
        self
    }
}

impl RenderOnce for PathInputField {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut input_slot = div().flex_min_w_0().child(self.input);

        if let Some(selector) = self.debug_selector {
            input_slot = input_slot.debug_selector(move || selector.to_string());
        }

        let mut row = h_stack(6.0).w_full().child(input_slot);

        if let Some((id, label, disabled, on_browse)) = self.browse {
            let mut button = Button::new(id, label)
                .secondary()
                .size(self.button_size)
                .disabled(disabled)
                .on_click(move |event, window, cx| on_browse(event, window, cx));

            if let Some(icon) = self.browse_icon {
                button = button.icon(icon);
            }

            row = row.child(button);
        }

        row
    }
}

/// Reusable state holder for a validated inline text input paired with a persisted scalar value
/// (such as quiet-hour time inputs or font-size steppers).
pub struct ValidatedInputSlot<T: Copy + PartialEq> {
    pub input: Entity<TextInputView>,
    blur_sub: Option<Subscription>,
    pub last_synced: T,
    pub invalid: bool,
}

impl<T: Copy + PartialEq> ValidatedInputSlot<T> {
    pub fn new(input: Entity<TextInputView>, initial: T) -> Self {
        Self {
            input,
            blur_sub: None,
            last_synced: initial,
            invalid: false,
        }
    }

    pub fn ensure_blur_subscription<V: 'static>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<V>,
        on_blur: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
    ) {
        if self.blur_sub.is_some() {
            return;
        }

        let focus = self.input.read(cx).focus_handle(cx);

        self.blur_sub = Some(
            cx.on_focus_out(&focus, window, move |this, _event, window, cx| {
                on_blur(this, window, cx);
            }),
        );
    }

    pub fn sync_from_saved(&mut self, saved: T, format: impl FnOnce(T) -> String, cx: &mut App) {
        if self.last_synced == saved && !self.invalid {
            return;
        }

        self.last_synced = saved;
        self.invalid = false;
        let formatted = format(saved);

        self.input.update(cx, |input, cx| {
            if input.text() != formatted {
                input.set_value(formatted, cx);
            }
        });
    }

    pub fn commit(
        &mut self,
        parse: impl FnOnce(&str) -> Option<T>,
        format: impl FnOnce(T) -> String,
        cx: &mut App,
    ) -> Option<T> {
        let raw = self.input.read(cx).text().trim().to_string();

        let Some(parsed) = parse(&raw) else {
            self.invalid = true;
            return None;
        };

        self.invalid = false;
        self.last_synced = parsed;
        let formatted = format(parsed);

        self.input.update(cx, |input, cx| {
            if input.text() != formatted {
                input.set_value(formatted, cx);
            }
        });

        Some(parsed)
    }

    pub fn reset_to_saved(&mut self, saved: T, format: impl FnOnce(T) -> String, cx: &mut App) {
        self.invalid = true;
        self.sync_from_saved(saved, format, cx);
    }

    pub fn clear_invalid(&mut self) -> bool {
        let was_invalid = self.invalid;
        self.invalid = false;
        was_invalid
    }
}

/// 30px square selectable icon chip for profile and provider icon pickers.
#[derive(IntoElement)]
pub struct IconChoiceChip {
    id: ElementId,
    selected: bool,
    content: AnyElement,
    debug_selector: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl IconChoiceChip {
    pub fn new(id: impl Into<ElementId>, content: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            selected: false,
            content: content.into_any_element(),
            debug_selector: None,
            on_click: None,
        }
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl Selectable for IconChoiceChip {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
}

impl RenderOnce for IconChoiceChip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control_hover;

        let mut chip = center_box()
            .id(self.id)
            .size(px(30.0))
            .surface(
                8.0,
                if self.selected {
                    theme.accent_border
                } else {
                    theme.border_subtle
                },
                if self.selected {
                    theme.accent_soft
                } else {
                    theme.bg_control
                },
            )
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .child(self.content);

        if self.selected {
            chip = chip.text_color(theme.accent);
        }

        if let Some(selector) = self.debug_selector {
            chip = chip.debug_selector(move || selector.to_string());
        }

        if let Some(handler) = self.on_click {
            chip = chip.on_click(move |event, window, cx| handler(event, window, cx));
        }

        chip
    }
}
