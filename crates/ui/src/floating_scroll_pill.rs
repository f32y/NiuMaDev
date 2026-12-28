use gpui::{
    App, ClickEvent, ElementId, FontWeight, InteractiveElement, IntoElement, ListState,
    MouseButton, ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement,
    Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::surface::SurfaceRim;
use crate::theme::{ActiveTheme, blend_hsla};

/// Returns whether a tail-following virtualized `ListState` is scrolled far enough above the
/// bottom edge (by more than `threshold_px`) to display a `FloatingScrollPill`.
pub fn should_show_scroll_to_bottom(list_state: &ListState, threshold_px: f32) -> bool {
    should_show_scroll_to_bottom_with_padding(list_state, 0.0, threshold_px)
}

/// Variant of [`should_show_scroll_to_bottom`] accounting for top+bottom padding applied to the
/// GPUI `list(...)` element.
pub fn should_show_scroll_to_bottom_with_padding(
    list_state: &ListState,
    vertical_padding_px: f32,
    threshold_px: f32,
) -> bool {
    if list_state.item_count() == 0
        || list_state.is_following_tail()
        || list_state.is_scrolled_to_end().unwrap_or(true)
    {
        return false;
    }

    let max_scroll_px = f32::from(list_state.max_offset_for_scrollbar().y);

    if max_scroll_px <= 0.5 {
        return false;
    }

    let scroll_top_px = -f32::from(list_state.scroll_px_offset_for_scrollbar().y);
    max_scroll_px + vertical_padding_px - scroll_top_px > threshold_px
}

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Bottom-centered floating glass pill button for jumping back to the latest item in a feed or log.
#[derive(IntoElement)]
pub struct FloatingScrollPill {
    id: ElementId,
    label: SharedString,
    icon: IconName,
    height: Pixels,
    debug_selector: Option<DebugSelectorFn>,
    on_click: Option<ClickHandler>,
}

impl FloatingScrollPill {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: IconName::ArrowDown,
            height: px(30.0),
            debug_selector: None,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = icon;
        self
    }

    pub fn height(mut self, height: Pixels) -> Self {
        self.height = height;
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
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

impl RenderOnce for FloatingScrollPill {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let mut surface = theme.bg_popover;
        surface.a = 1.0;

        let mut hover_bg = blend_hsla(
            surface,
            theme.fg_primary,
            if theme.is_dark() { 0.08 } else { 0.04 },
        );
        hover_bg.a = 1.0;
        let radius = self.height * 0.5;
        let compact = self.height <= px(28.0);
        let text_size = if compact { px(11.5) } else { px(12.0) };
        let icon_size = if compact { px(12.0) } else { px(13.0) };
        let gap = if compact { px(5.0) } else { px(6.0) };

        let mut pill = div()
            .id(self.id)
            .relative()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .gap(gap)
            .h(self.height)
            .px(px(12.0))
            .rounded_full()
            .border_1()
            .border_color(theme.border_strong)
            .bg(surface)
            .shadow(theme.shadow_glass.clone())
            .text_size(text_size)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_primary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            });

        if let Some(selector) = self.debug_selector {
            pill = pill.debug_selector(selector);
        }

        if let Some(handler) = self.on_click {
            pill = pill.on_click(move |event, window, cx| {
                handler(event, window, cx);
            });
        }

        div()
            .absolute()
            .bottom(px(12.0))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(
                pill.child(SurfaceRim::specular_top(radius, theme.surface_specular_top))
                    .child(
                        Icon::new(self.icon)
                            .size(icon_size)
                            .color(theme.fg_secondary),
                    )
                    .child(self.label),
            )
    }
}
