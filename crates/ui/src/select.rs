use std::rc::Rc;

use gpui::{
    Anchor, AnyView, App, CursorStyle, Div, ElementId, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Window, anchored, deferred, div, point, px, svg,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::overlay_host::OVERLAY_PRIORITY_SELECT;
use crate::overlay_transition::{OverlayMotion, overlay_surface_transition};
use crate::styled_ext::Disableable;
use crate::theme::ActiveTheme;

type SelectHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

type OpenChangeHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

type TooltipBuilder = Box<dyn Fn(&mut Window, &mut App) -> AnyView + 'static>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SelectAlign {
    Left,
    #[default]
    Right,
}

#[derive(Clone, Debug, PartialEq)]
enum SelectLeading {
    Icon(IconName),
    SvgPath(SharedString),
    ColorDot(Hsla),
    SplitColorDot(Hsla, Hsla),
}

#[derive(Clone, Debug)]
pub struct SelectOption {
    pub label: SharedString,
    pub description: Option<SharedString>,
    trailing_mono: Option<SharedString>,
    leading: Option<SelectLeading>,
    warn_highlight: bool,
}

impl SelectOption {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            description: None,
            trailing_mono: None,
            leading: None,
            warn_highlight: false,
        }
    }

    pub fn with_description(
        label: impl Into<SharedString>,
        description: impl Into<SharedString>,
    ) -> Self {
        Self {
            label: label.into(),
            description: Some(description.into()),
            trailing_mono: None,
            leading: None,
            warn_highlight: false,
        }
    }

    pub fn leading_icon(mut self, icon: IconName) -> Self {
        self.leading = Some(SelectLeading::Icon(icon));

        self
    }

    pub fn leading_color(mut self, color: Hsla) -> Self {
        self.leading = Some(SelectLeading::ColorDot(color));

        self
    }

    pub fn leading_split_color(mut self, left: Hsla, right: Hsla) -> Self {
        self.leading = Some(SelectLeading::SplitColorDot(left, right));

        self
    }

    pub fn trailing_mono(mut self, text: impl Into<SharedString>) -> Self {
        self.trailing_mono = Some(text.into());

        self
    }

    pub fn leading_svg_path(mut self, path: impl Into<SharedString>) -> Self {
        self.leading = Some(SelectLeading::SvgPath(path.into()));

        self
    }

    pub fn warn_highlight(mut self, warn: bool) -> Self {
        self.warn_highlight = warn;

        self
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
    compact: bool,
    open_upward: bool,
    warn_highlight: bool,
    leading: Option<SelectLeading>,
    min_width: Pixels,
    menu_width: Option<Pixels>,
    priority: usize,
    tooltip: Option<TooltipBuilder>,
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
            compact: false,
            open_upward: false,
            warn_highlight: false,
            leading: None,
            min_width: px(144.0),
            menu_width: None,
            priority: OVERLAY_PRIORITY_SELECT,
            tooltip: None,
            on_select: None,
            on_open_change: None,
        }
    }

    pub fn align(mut self, align: SelectAlign) -> Self {
        self.align = align;

        self
    }

    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;

        self
    }

    pub fn open_upward(mut self, open_upward: bool) -> Self {
        self.open_upward = open_upward;

        self
    }

    pub fn warn_highlight(mut self, warn: bool) -> Self {
        self.warn_highlight = warn;

        self
    }

    pub fn leading_icon(mut self, icon: IconName) -> Self {
        self.leading = Some(SelectLeading::Icon(icon));

        self
    }

    pub fn leading_svg_path(mut self, path: impl Into<SharedString>) -> Self {
        self.leading = Some(SelectLeading::SvgPath(path.into()));

        self
    }

    pub fn leading_color(mut self, color: Hsla) -> Self {
        self.leading = Some(SelectLeading::ColorDot(color));

        self
    }

    pub fn leading_split_color(mut self, left: Hsla, right: Hsla) -> Self {
        self.leading = Some(SelectLeading::SplitColorDot(left, right));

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

    pub fn tooltip(mut self, builder: impl Fn(&mut Window, &mut App) -> AnyView + 'static) -> Self {
        self.tooltip = Some(Box::new(builder));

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

        let hover_bg = if self.compact {
            theme.bg_control
        } else {
            theme.bg_control_hover
        };

        let trigger_bg = if self.compact {
            if self.open {
                theme.bg_control
            } else {
                Hsla::transparent_black()
            }
        } else if self.open {
            theme.bg_control_hover
        } else {
            theme.bg_control
        };

        let trigger_debug_id = self.id.clone();

        let mut trigger = div()
            .id(self.id.clone())
            .debug_selector(move || trigger_debug_id.to_string())
            .flex()
            .items_center()
            .justify_between()
            .rounded_full()
            .bg(trigger_bg)
            .flex_shrink_0();

        if self.compact {
            let compact_fg = if self.disabled {
                theme.fg_muted
            } else if self.warn_highlight {
                theme.warn
            } else {
                theme.fg_secondary
            };

            trigger = trigger
                .gap(px(5.0))
                .h(px(28.0))
                .px(px(9.0))
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(compact_fg);
        } else {
            trigger = trigger
                .gap(px(10.0))
                .min_w(self.min_width)
                .h(px(32.0))
                .pl(px(14.0))
                .pr(px(11.0))
                .text_size(px(13.0))
                .text_color(if self.disabled {
                    theme.fg_muted
                } else if self.warn_highlight {
                    theme.warn
                } else {
                    theme.fg_primary
                });
        }

        let effective_leading = self.leading.or_else(|| {
            self.options
                .get(self.selected_index)
                .and_then(|opt| opt.leading.clone())
        });

        let mut trigger_left = div()
            .flex()
            .items_center()
            .gap(px(if self.compact { 5.0 } else { 8.0 }))
            .min_w_0();

        match effective_leading {
            Some(SelectLeading::Icon(icon)) => {
                let icon_color = if self.disabled {
                    theme.fg_muted
                } else if self.warn_highlight {
                    theme.warn
                } else {
                    theme.fg_muted
                };

                trigger_left = trigger_left.child(Icon::new(icon).size(px(13.0)).color(icon_color));
            }
            Some(SelectLeading::SvgPath(path)) => {
                let icon_color = if self.disabled {
                    theme.fg_muted
                } else {
                    theme.fg_primary
                };

                trigger_left = trigger_left.child(
                    svg()
                        .path(path)
                        .size(px(14.0))
                        .flex_shrink_0()
                        .text_color(icon_color),
                );
            }
            Some(SelectLeading::ColorDot(color)) => {
                trigger_left = trigger_left.child(render_color_dot(color, theme.border_strong));
            }
            Some(SelectLeading::SplitColorDot(left, right)) => {
                trigger_left =
                    trigger_left.child(render_split_color_dot(left, right, theme.border_strong));
            }
            None => {}
        }

        trigger_left = trigger_left.child(div().truncate().child(selected_label));

        trigger = trigger.child(trigger_left).child(
            Icon::new(IconName::ChevronDown)
                .size(px(12.0))
                .color(theme.fg_muted),
        );

        if let Some(builder) = self.tooltip {
            trigger = trigger.tooltip(move |window, cx| builder(window, cx));
        }

        if self.disabled {
            trigger = trigger
                .opacity(0.48)
                .cursor(CursorStyle::OperationNotAllowed);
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

            let mut menu = crate::popover_menu::popover_surface_div(theme)
                .flex()
                .flex_col()
                .gap(px(2.0))
                .min_w(menu_min_width)
                .p(px(5.0));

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

                let label_color = if option.warn_highlight {
                    theme.warn
                } else {
                    theme.fg_primary
                };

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
                            .text_color(label_color)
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

                let mut content = div().flex().items_center().gap(px(8.0)).flex_1().min_w_0();

                match option.leading {
                    Some(SelectLeading::SvgPath(path)) => {
                        content = content.child(
                            svg()
                                .path(path)
                                .size(px(15.0))
                                .flex_shrink_0()
                                .text_color(theme.fg_primary),
                        );
                    }
                    Some(SelectLeading::Icon(icon)) => {
                        content = content.child(Icon::new(icon).size(px(14.0)).color(
                            if option.warn_highlight {
                                theme.warn
                            } else {
                                theme.fg_muted
                            },
                        ));
                    }
                    Some(SelectLeading::ColorDot(color)) => {
                        content = content.child(render_color_dot(color, theme.border_strong));
                    }
                    Some(SelectLeading::SplitColorDot(left, right)) => {
                        content =
                            content.child(render_split_color_dot(left, right, theme.border_strong));
                    }
                    None => {}
                }

                content = content.child(text_col);

                let mut trailing = div().flex().items_center().gap(px(8.0)).flex_shrink_0();

                if let Some(mono) = option.trailing_mono {
                    trailing = trailing.child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.0))
                            .text_color(theme.fg_muted)
                            .child(mono),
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
                    .child(content);

                if is_selected {
                    trailing = trailing
                        .child(Icon::new(IconName::Check).size(px(14.0)).color(label_color));

                    item = item.bg(theme.bg_control).child(trailing);
                } else {
                    item = item.hover(move |s| s.bg(row_hover_bg)).child(trailing);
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

            let (corner, pivot, offset_y, anim_offset_y) = match (self.align, self.open_upward) {
                (SelectAlign::Left, false) => (Anchor::TopLeft, point(0.0, 0.0), px(6.0), px(-4.0)),
                (SelectAlign::Right, false) => {
                    (Anchor::TopRight, point(1.0, 0.0), px(6.0), px(-4.0))
                }
                (SelectAlign::Left, true) => {
                    (Anchor::BottomLeft, point(0.0, 1.0), px(-34.0), px(4.0))
                }
                (SelectAlign::Right, true) => {
                    (Anchor::BottomRight, point(1.0, 1.0), px(-34.0), px(4.0))
                }
            };

            let animated_menu = overlay_surface_transition(
                (ElementId::from(self.id), "select-sheet"),
                self.open,
                OverlayMotion::popover(pivot, anim_offset_y),
                menu,
            );

            root = root.child(
                div().relative().size_0().child(
                    deferred(
                        anchored()
                            .anchor(corner)
                            .offset(point(px(0.0), offset_y))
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

fn render_color_dot(color: Hsla, border_color: Hsla) -> Div {
    div()
        .size(px(12.0))
        .rounded_full()
        .bg(color)
        .border_1()
        .border_color(border_color)
        .flex_shrink_0()
}

fn render_split_color_dot(left: Hsla, right: Hsla, border_color: Hsla) -> Div {
    div()
        .relative()
        .size(px(14.0))
        .flex_shrink_0()
        .child(div().absolute().inset_0().rounded_full().bg(left))
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .w(px(7.0))
                .h(px(14.0))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .size(px(14.0))
                        .rounded_full()
                        .bg(right),
                ),
        )
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded_full()
                .border_1()
                .border_color(border_color),
        )
}
