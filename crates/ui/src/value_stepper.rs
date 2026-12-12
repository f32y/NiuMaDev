use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Pixels, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::button::IconButton;
use crate::styled_ext::{Disableable, UiSize};
use crate::theme::ActiveTheme;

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

    pub fn size(mut self, size: UiSize) -> Self {
        self.size = size;

        self
    }

    pub fn value_width(mut self, width: Pixels) -> Self {
        if let StepperCenter::Label { width: slot, .. } = &mut self.center {
            *slot = width;
        }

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

        let mut row = div().flex().items_center().gap(px(6.0));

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
