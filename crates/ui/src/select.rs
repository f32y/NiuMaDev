use std::rc::Rc;

use gpui::{
    Anchor, App, ElementId, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, RenderOnce, SharedString, Styled, Window, anchored, deferred, div,
    point, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::overlay_host::OVERLAY_PRIORITY_SELECT;
use crate::overlay_transition::{OverlayMotion, overlay_surface_transition};
use crate::styled_ext::Disableable;
use crate::theme::ActiveTheme;

type SelectHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

type OpenChangeHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectAlign {
    Left,
    #[default]
    Right,
}

#[derive(Clone, Debug)]
pub struct SelectOption {
    pub label: SharedString,
    pub description: Option<SharedString>,
}

impl SelectOption {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            description: None,
        }
    }

    pub fn with_description(
        label: impl Into<SharedString>,
        description: impl Into<SharedString>,
    ) -> Self {
        Self {
            label: label.into(),
            description: Some(description.into()),
        }
    }
}

/// Capsule pill dropdown with a floating rounded option sheet supporting descriptions and checkmarks.
#[derive(IntoElement)]
pub struct Select {
    id: SharedString,
    options: Vec<SelectOption>,
    selected_index: usize,
    open: bool,
    mounted: Option<bool>,
    disabled: bool,
    align: SelectAlign,
    min_width: Pixels,
    menu_width: Option<Pixels>,
    priority: usize,
    on_select: Option<SelectHandler>,
    on_open_change: Option<OpenChangeHandler>,
}

impl Select {
    pub fn new(
        id: impl Into<SharedString>,
        options: Vec<SelectOption>,
        selected_index: usize,
        open: bool,
    ) -> Self {
        Self {
            id: id.into(),
            options,
            selected_index,
            open,
            mounted: None,
            disabled: false,
            align: SelectAlign::Right,
            min_width: px(144.0),
            menu_width: None,
            priority: OVERLAY_PRIORITY_SELECT,
            on_select: None,
            on_open_change: None,
        }
    }

    pub fn align(mut self, align: SelectAlign) -> Self {
        self.align = align;

        self
    }

    pub fn min_width(mut self, width: Pixels) -> Self {
        self.min_width = width;

        self
    }

    pub fn menu_width(mut self, width: Pixels) -> Self {
        self.menu_width = Some(width);

        self
    }

    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;

        self
    }

    pub fn mounted(mut self, mounted: bool) -> Self {
        self.mounted = Some(mounted);

        self
    }

    pub fn on_select(mut self, handler: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(handler));

        self
    }

    pub fn on_open_change(
        mut self,
        handler: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_open_change = Some(Rc::new(handler));

        self
    }
}

impl Disableable for Select {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;

        self
    }
}

impl RenderOnce for Select {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let has_descriptions = self.options.iter().any(|opt| opt.description.is_some());

        let selected_label = self
            .options
            .get(self.selected_index)
            .map(|opt| opt.label.clone())
            .unwrap_or_default();

        let hover_bg = theme.bg_control_hover;

        let mut trigger = div()
            .id(self.id.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .min_w(self.min_width)
            .h(px(32.0))
            .pl(px(14.0))
            .pr(px(11.0))
            .rounded_full()
            .bg(if self.open {
                theme.bg_control_hover
            } else {
                theme.bg_control
            })
            .text_size(px(13.0))
            .text_color(theme.fg_primary)
            .flex_shrink_0()
            .child(div().truncate().child(selected_label))
            .child(
                Icon::new(IconName::ChevronDown)
                    .size(px(12.0))
                    .color(theme.fg_muted),
            );

        if self.disabled {
            trigger = trigger.opacity(0.45);
        } else {
            trigger = trigger.cursor_pointer().hover(move |s| s.bg(hover_bg));

            if !self.open
                && let Some(on_open_change) = self.on_open_change.as_ref().map(Rc::clone)
            {
                trigger = trigger.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                    cx.stop_propagation();

                    on_open_change(&true, window, cx);
                });
            }
        }

        let mut root = div().flex().flex_col();

        root = match self.align {
            SelectAlign::Left => root.items_start(),
            SelectAlign::Right => root.items_end(),
        };

        root = root.child(trigger);

        let is_mounted = self.mounted.unwrap_or(self.open);

        if is_mounted && !self.disabled {
            let menu_min_width = self.menu_width.unwrap_or_else(|| {
                if has_descriptions {
                    px(268.0)
                } else {
                    self.min_width.max(px(172.0))
                }
            });

            let row_hover_bg = theme.bg_control;

            let mut menu = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .min_w(menu_min_width)
                .p(px(5.0))
                .rounded(px(12.0))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.bg_popover)
                .shadow(theme.shadow_popover.clone());

            if self.open {
                menu = menu
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                        cx.stop_propagation();
                    });

                if let Some(on_dismiss) = self.on_open_change.as_ref().map(Rc::clone) {
                    menu = menu.on_mouse_down_out(move |_event, window, cx| {
                        on_dismiss(&false, window, cx);
                    });
                }
            }

            for (index, option) in self.options.into_iter().enumerate() {
                let is_selected = index == self.selected_index;
                let on_select = self.on_select.as_ref().map(Rc::clone);
                let on_close = self.on_open_change.as_ref().map(Rc::clone);

                let mut text_col = div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(option.label),
                    );

                if let Some(description) = option.description {
                    text_col = text_col.child(
                        div()
                            .text_size(px(12.0))
                            .line_height(px(16.0))
                            .text_color(theme.fg_muted)
                            .child(description),
                    );
                }

                let mut item = div()
                    .id((self.id.clone(), index))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .child(text_col);

                if is_selected {
                    item = item.bg(theme.bg_control).child(
                        Icon::new(IconName::Check)
                            .size(px(14.0))
                            .color(theme.fg_primary),
                    );
                } else {
                    item = item.hover(move |s| s.bg(row_hover_bg));
                }

                if self.open {
                    item = item.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                        cx.stop_propagation();

                        if let Some(handler) = &on_select {
                            handler(&index, window, cx);
                        }

                        if let Some(close) = &on_close {
                            close(&false, window, cx);
                        }
                    });
                }

                menu = menu.child(item);
            }

            let (corner, pivot) = match self.align {
                SelectAlign::Left => (Anchor::TopLeft, point(0.0, 0.0)),
                SelectAlign::Right => (Anchor::TopRight, point(1.0, 0.0)),
            };

            let animated_menu = overlay_surface_transition(
                (ElementId::from(self.id), "select-sheet"),
                self.open,
                OverlayMotion::popover(pivot, px(-4.0)),
                menu,
            );

            root = root.child(
                div().relative().size_0().child(
                    deferred(
                        anchored()
                            .anchor(corner)
                            .offset(point(px(0.0), px(6.0)))
                            .snap_to_window_with_margin(px(8.0))
                            .child(animated_menu),
                    )
                    .with_priority(self.priority),
                ),
            );
        }

        root
    }
}
