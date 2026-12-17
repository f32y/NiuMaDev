use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, ClickEvent, Entity, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    Window, div, px,
};

use crate::assets::IconName;
use crate::button::IconButton;
use crate::styled_ext::UiSize;
use crate::text_input::TextInputView;
use crate::theme::ActiveTheme;
use crate::tooltip::tooltip_text;

type ActionHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

type KeyDownHandler = Box<dyn Fn(&KeyDownEvent, &mut Window, &mut App) + 'static>;

/// Floating top-right search bar pairing a [`TextInputView`] with match counter,
/// case-sensitivity toggle (`Aa`), previous/next navigation, and dismiss controls.
#[derive(IntoElement)]
pub struct FindBar {
    id: SharedString,
    input: Entity<TextInputView>,
    counter_text: SharedString,
    case_sensitive: bool,
    match_case_tooltip: SharedString,
    debug_selector: Option<DebugSelectorFn>,
    on_capture_key_down: Option<KeyDownHandler>,
    on_toggle_case: Option<ActionHandler>,
    on_prev: Option<ActionHandler>,
    on_next: Option<ActionHandler>,
    on_close: Option<ActionHandler>,
}

impl FindBar {
    pub fn new(id: impl Into<SharedString>, input: Entity<TextInputView>) -> Self {
        Self {
            id: id.into(),
            input,
            counter_text: SharedString::new_static(""),
            case_sensitive: false,
            match_case_tooltip: SharedString::new_static("Match Case"),
            debug_selector: None,
            on_capture_key_down: None,
            on_toggle_case: None,
            on_prev: None,
            on_next: None,
            on_close: None,
        }
    }

    pub fn counter_text(mut self, text: impl Into<SharedString>) -> Self {
        self.counter_text = text.into();

        self
    }

    pub fn case_sensitive(mut self, case_sensitive: bool) -> Self {
        self.case_sensitive = case_sensitive;

        self
    }

    pub fn match_case_tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.match_case_tooltip = tooltip.into();

        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));

        self
    }

    pub fn on_capture_key_down(
        mut self,
        handler: impl Fn(&KeyDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_capture_key_down = Some(Box::new(handler));

        self
    }

    pub fn on_toggle_case(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle_case = Some(Box::new(handler));

        self
    }

    pub fn on_prev(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_prev = Some(Box::new(handler));

        self
    }

    pub fn on_next(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_next = Some(Box::new(handler));

        self
    }

    pub fn on_close(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_close = Some(Box::new(handler));

        self
    }
}

impl RenderOnce for FindBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control;
        let active_bg = theme.accent_soft;
        let active_fg = theme.accent;
        let muted = theme.fg_muted;

        let mut case_btn = div()
            .id((self.id.clone(), 1usize))
            .flex()
            .items_center()
            .justify_center()
            .px(px(6.0))
            .h(px(24.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(if self.case_sensitive {
                active_fg
            } else {
                muted
            })
            .when(self.case_sensitive, |el| el.bg(active_bg))
            .hover(move |s| s.bg(hover_bg))
            .tooltip(tooltip_text(self.match_case_tooltip))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child("Aa");

        if let Some(handler) = self.on_toggle_case {
            case_btn = case_btn.on_click(move |event, window, cx| {
                cx.stop_propagation();

                handler(event, window, cx);
            });
        }

        let mut prev_btn = IconButton::new((self.id.clone(), 2usize), IconName::ChevronUp)
            .size(UiSize::Xs)
            .ghost()
            .stop_propagation();

        if let Some(handler) = self.on_prev {
            prev_btn = prev_btn.on_click(move |event, window, cx| handler(event, window, cx));
        }

        let mut next_btn = IconButton::new((self.id.clone(), 3usize), IconName::ChevronDown)
            .size(UiSize::Xs)
            .ghost()
            .stop_propagation();

        if let Some(handler) = self.on_next {
            next_btn = next_btn.on_click(move |event, window, cx| handler(event, window, cx));
        }

        let mut close_btn = IconButton::new((self.id.clone(), 4usize), IconName::X)
            .size(UiSize::Xs)
            .ghost()
            .stop_propagation();

        if let Some(handler) = self.on_close {
            close_btn = close_btn.on_click(move |event, window, cx| handler(event, window, cx));
        }

        let mut root = div()
            .id(self.id)
            .absolute()
            .top(px(10.0))
            .right(px(14.0))
            .occlude()
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_popover)
            .shadow(theme.shadow_popover.clone())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if let Some(selector) = self.debug_selector {
            root = root.debug_selector(selector);
        }

        if let Some(handler) = self.on_capture_key_down {
            root = root.capture_key_down(move |event, window, cx| handler(event, window, cx));
        }

        root.child(div().w(px(196.0)).child(self.input))
            .when(!self.counter_text.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(4.0))
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child(self.counter_text),
                )
            })
            .child(case_btn)
            .child(prev_btn)
            .child(next_btn)
            .child(close_btn)
    }
}
