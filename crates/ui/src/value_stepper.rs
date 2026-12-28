use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Pixels, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::button::IconButton;
use crate::styled_ext::{Disableable, UiSize, h_stack};
use crate::text_input::TextInputView;
use crate::theme::ActiveTheme;

/// Numeric bounds and stepping operations for [`ValueStepper::for_value`].
pub trait StepperValue: Copy + 'static {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self;

    fn bounds_state(self, min: Self, max: Self, default: Self, eps: Self) -> (bool, bool, bool);
}

impl StepperValue for u8 {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self {
        (i16::from(self) + i16::from(dir) * i16::from(step)).clamp(i16::from(min), i16::from(max))
            as u8
    }

    fn bounds_state(self, min: Self, max: Self, default: Self, _eps: Self) -> (bool, bool, bool) {
        (self <= min, self >= max, self == default)
    }
}

impl StepperValue for f32 {
    fn step_clamped(self, dir: i8, step: Self, min: Self, max: Self) -> Self {
        (((self + f32::from(dir) * step) / step).round() * step).clamp(min, max)
    }

    fn bounds_state(self, min: Self, max: Self, default: Self, eps: Self) -> (bool, bool, bool) {
        (
            self <= min + eps,
            self >= max - eps,
            (self - default).abs() < eps,
        )
    }
}

/// Static range and label formatter specification for a typed [`ValueStepper`].
#[derive(Clone, Copy)]
pub struct StepperSpec<T> {
    pub min: T,
    pub max: T,
    pub step: T,
    pub default: T,
    pub epsilon: T,
    pub format: fn(T) -> SharedString,
}

/// Wraps an inline text input with `up`/`down` arrow key stepping and a stable debug selector.
pub fn steppable_input_box(
    debug_id: &'static str,
    width: Pixels,
    input: Entity<TextInputView>,
    on_step: impl Fn(i32, bool, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .debug_selector(move || debug_id.to_string())
        .w(width)
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            let dir = match event.keystroke.key.as_str() {
                "up" => 1,
                "down" => -1,
                _ => return,
            };

            cx.stop_propagation();
            on_step(dir, event.keystroke.modifiers.shift, window, cx);
        })
        .child(input)
}

const DEFAULT_VALUE_WIDTH: Pixels = px(54.0);

type StepHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

enum StepperCenter {
    Label { text: SharedString, width: Pixels },
    Custom(AnyElement),
}

/// Inline numeric stepper (`[reset] [-] [value] [+]`).
///
/// Renders the optional reset button to the left of `-` so toggling reset
/// visibility inside a right-aligned row never shifts the `-` / `+` buttons.
#[derive(IntoElement)]
pub struct ValueStepper {
    id: SharedString,
    size: UiSize,
    center: StepperCenter,
    disabled: bool,
    decrement_disabled: bool,
    increment_disabled: bool,
    show_reset: bool,
    on_decrement: Option<StepHandler>,
    on_increment: Option<StepHandler>,
    on_reset: Option<StepHandler>,
}

impl ValueStepper {
    /// Creates a stepper with a centered read-only value label.
    pub fn new(id: impl Into<SharedString>, value: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            size: UiSize::Sm,
            center: StepperCenter::Label {
                text: value.into(),
                width: DEFAULT_VALUE_WIDTH,
            },
            disabled: false,
            decrement_disabled: false,
            increment_disabled: false,
            show_reset: true,
            on_decrement: None,
            on_increment: None,
            on_reset: None,
        }
    }

    /// Creates a stepper with a custom center element (e.g. a manual `TextInputView`).
    pub fn custom(id: impl Into<SharedString>, center: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            size: UiSize::Sm,
            center: StepperCenter::Custom(center.into_any_element()),
            disabled: false,
            decrement_disabled: false,
            increment_disabled: false,
            show_reset: true,
            on_decrement: None,
            on_increment: None,
            on_reset: None,
        }
    }

    /// Creates a typed stepper bound to `current` and `spec`, deriving min/max/reset bounds and
    /// stepped target values automatically.
    pub fn for_value<T: StepperValue>(
        id: impl Into<SharedString>,
        current: T,
        spec: StepperSpec<T>,
        on_change: impl Fn(T, &mut Window, &mut App) + 'static,
    ) -> Self {
        let (at_min, at_max, is_default) =
            current.bounds_state(spec.min, spec.max, spec.default, spec.epsilon);
        let dec_next = current.step_clamped(-1, spec.step, spec.min, spec.max);
        let inc_next = current.step_clamped(1, spec.step, spec.min, spec.max);
        let on_change = Rc::new(on_change);

        let make_handler = |next: T| {
            let on_change = Rc::clone(&on_change);
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                on_change(next, window, cx);
            }
        };

        Self::new(id, (spec.format)(current))
            .decrement_disabled(at_min)
            .increment_disabled(at_max)
            .on_decrement(make_handler(dec_next))
            .on_increment(make_handler(inc_next))
            .show_reset(!is_default)
            .on_reset(make_handler(spec.default))
    }

    pub fn size(mut self, size: UiSize) -> Self {
        self.size = size;
        self
    }

    pub fn decrement_disabled(mut self, disabled: bool) -> Self {
        self.decrement_disabled = disabled;
        self
    }

    pub fn increment_disabled(mut self, disabled: bool) -> Self {
        self.increment_disabled = disabled;
        self
    }

    pub fn show_reset(mut self, show: bool) -> Self {
        self.show_reset = show;
        self
    }

    pub fn on_decrement(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_decrement = Some(Box::new(handler));
        self
    }

    pub fn on_increment(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_increment = Some(Box::new(handler));
        self
    }

    pub fn on_reset(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_reset = Some(Box::new(handler));
        self
    }
}

impl Disableable for ValueStepper {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for ValueStepper {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let base_id = self.id;
        let mut row = h_stack(6.0);

        if self.show_reset
            && let Some(on_reset) = self.on_reset
        {
            let reset_selector = base_id.clone();

            row = row.child(
                div()
                    .flex_shrink_0()
                    .debug_selector(move || format!("{reset_selector}-reset"))
                    .child(
                        IconButton::new(
                            (gpui::ElementId::from(base_id.clone()), "reset"),
                            IconName::RotateCcw,
                        )
                        .size(self.size)
                        .ghost()
                        .disabled(self.disabled)
                        .on_click(move |event, window, cx| on_reset(event, window, cx)),
                    ),
            );
        }

        let mut dec_btn = IconButton::new(
            (gpui::ElementId::from(base_id.clone()), "dec"),
            IconName::Minus,
        )
        .size(self.size)
        .outline()
        .disabled(self.disabled || self.decrement_disabled);

        if let Some(on_decrement) = self.on_decrement {
            dec_btn = dec_btn.on_click(move |event, window, cx| on_decrement(event, window, cx));
        }

        let center = match self.center {
            StepperCenter::Label { text, width } => div()
                .w(width)
                .text_center()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(text)
                .into_any_element(),
            StepperCenter::Custom(element) => element,
        };

        let mut inc_btn = IconButton::new(
            (gpui::ElementId::from(base_id.clone()), "inc"),
            IconName::Plus,
        )
        .size(self.size)
        .outline()
        .disabled(self.disabled || self.increment_disabled);

        if let Some(on_increment) = self.on_increment {
            inc_btn = inc_btn.on_click(move |event, window, cx| on_increment(event, window, cx));
        }

        let dec_selector = base_id.clone();
        let inc_selector = base_id;

        row.child(
            div()
                .flex_shrink_0()
                .debug_selector(move || format!("{dec_selector}-dec"))
                .child(dec_btn),
        )
        .child(center)
        .child(
            div()
                .flex_shrink_0()
                .debug_selector(move || format!("{inc_selector}-inc"))
                .child(inc_btn),
        )
    }
}
