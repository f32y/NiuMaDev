use std::rc::Rc;

use gpui::{
    App, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::theme::ActiveTheme;

type SelectHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

#[derive(Clone, Debug)]
pub struct SegmentOption {
    pub label: Option<SharedString>,
    pub icon: Option<IconName>,
}

impl SegmentOption {
    pub fn text(label: impl Into<SharedString>) -> Self {
        Self {
            label: Some(label.into()),
            icon: None,
        }
    }

    pub fn icon(icon: IconName) -> Self {
        Self {
            label: None,
            icon: Some(icon),
        }
    }

    pub fn with_icon(icon: IconName, label: impl Into<SharedString>) -> Self {
        Self {
            label: Some(label.into()),
            icon: Some(icon),
        }
    }
}

/// Capsule segmented radio control with a crisp bordered white thumb on a soft neutral track.
#[derive(IntoElement)]
pub struct SegmentedControl {
    id: SharedString,
    options: Vec<SegmentOption>,
    selected_index: usize,
    on_select: Option<SelectHandler>,
}

impl SegmentedControl {
    pub fn new(
        id: impl Into<SharedString>,
        options: Vec<SegmentOption>,
        selected_index: usize,
    ) -> Self {
        Self {
            id: id.into(),
            options,
            selected_index,
            on_select: None,
        }
    }

    pub fn on_select(mut self, handler: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(handler));

        self
    }
}

impl RenderOnce for SegmentedControl {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut track = div()
            .id(self.id.clone())
            .flex()
            .items_center()
            .gap(px(2.0))
            .h(px(32.0))
            .p(px(2.0))
            .rounded_full()
            .bg(theme.bg_control)
            .flex_shrink_0();

        for (index, option) in self.options.into_iter().enumerate() {
            let is_selected = index == self.selected_index;
            let icon_only = option.label.is_none();

            let fg = if is_selected {
                theme.fg_primary
            } else {
                theme.fg_secondary
            };

            let hover_fg = theme.fg_primary;

            let mut item = div()
                .id((self.id.clone(), index))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .h(px(28.0))
                .px(if icon_only { px(10.0) } else { px(12.0) })
                .rounded_full()
                .border_1()
                .text_size(px(13.0))
                .text_color(fg)
                .cursor_pointer();

            if is_selected {
                item = item
                    .bg(theme.bg_control_active)
                    .border_color(theme.border_strong)
                    .font_weight(FontWeight::MEDIUM)
                    .shadow(theme.shadow_pill.clone());
            } else {
                item = item
                    .border_color(Hsla::transparent_black())
                    .hover(move |s| s.text_color(hover_fg));
            }

            if let Some(icon) = option.icon {
                item = item.child(Icon::new(icon).size(px(14.0)).color(fg));
            }

            if let Some(label) = option.label {
                item = item.child(label);
            }

            if let Some(handler) = self.on_select.as_ref().map(Rc::clone) {
                item = item.on_click(move |_event, window, cx| handler(&index, window, cx));
            }

            track = track.child(item);
        }

        track
    }
}
