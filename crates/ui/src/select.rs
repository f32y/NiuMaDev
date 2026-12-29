use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyView, App, Div, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement,
    Styled, Window, div, px, svg,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::menu_chrome::{
    SelectAlign, aligned_dropdown_root, dropdown_placement, dropdown_trigger_pill, menu_option_row,
    menu_popover_surface, menu_trailing_with_check, select_menu_viewport_max_height,
};
use crate::overlay_host::{
    OVERLAY_PRIORITY_SELECT, OverlayAction, TransientOverlayKind, active_overlay_matches,
    anchored_overlay, close_presence_overlay, dismiss_active_overlay, open_presence_overlay,
};
use crate::overlay_transition::AnimatedPresence;
use crate::scroll_area::ScrollArea;
use crate::styled_ext::{Disableable, StyledExt, h_stack, text_el, v_stack};
use crate::theme::{ActiveTheme, Theme};

type SelectHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

type OpenChangeHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

type TooltipBuilder = Box<dyn Fn(&mut Window, &mut App) -> AnyView + 'static>;

#[derive(Clone, Debug, PartialEq)]
enum SelectLeading {
    Icon(IconName),
    SvgPath(SharedString),
    ColorDot(Hsla),
    SplitColorDot(Hsla, Hsla),
}

impl SelectLeading {
    fn render(self, sizes: (f32, f32), warn: bool, disabled: bool, theme: &Theme) -> AnyElement {
        let icon_color = if !disabled && warn {
            theme.warn
        } else {
            theme.fg_muted
        };

        let svg_color = if disabled {
            theme.fg_muted
        } else {
            theme.fg_primary
        };

        match self {
            Self::Icon(icon) => Icon::new(icon)
                .size(px(sizes.0))
                .color(icon_color)
                .into_any_element(),
            Self::SvgPath(path) => svg()
                .path(path)
                .size(px(sizes.1))
                .flex_shrink_0()
                .text_color(svg_color)
                .into_any_element(),
            Self::ColorDot(color) => div()
                .size(px(12.0))
                .rounded_full()
                .bg(color)
                .border_1()
                .border_color(theme.border_strong)
                .flex_shrink_0()
                .into_any_element(),
            Self::SplitColorDot(left, right) => {
                render_split_color_dot(left, right, theme.border_strong).into_any_element()
            }
        }
    }
}

macro_rules! impl_leading_and_warn_setters {
    () => {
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
        pub fn warn_highlight(mut self, warn: bool) -> Self {
            self.warn_highlight = warn;
            self
        }
    };
}

#[derive(Clone, Debug)]
pub struct SelectOption {
    pub label: SharedString,
    pub description: Option<SharedString>,
    trailing_label: Option<SharedString>,
    trailing_mono: Option<SharedString>,
    leading: Option<SelectLeading>,
    warn_highlight: bool,
}

impl SelectOption {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            description: None,
            trailing_label: None,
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
            description: Some(description.into()),
            ..Self::new(label)
        }
    }

    pub fn trailing_label(mut self, text: impl Into<SharedString>) -> Self {
        self.trailing_label = Some(text.into());
        self
    }

    pub fn trailing_mono(mut self, text: impl Into<SharedString>) -> Self {
        self.trailing_mono = Some(text.into());
        self
    }

    impl_leading_and_warn_setters!();
}

/// Returns whether any uncontrolled `Select::auto` dropdown is currently open.
pub fn has_active_select(cx: &App) -> bool {
    active_overlay_matches(TransientOverlayKind::AutoSelect, None, cx)
}

/// Returns whether the uncontrolled `Select::auto` with the given `id` is currently open.
pub fn is_select_open(id: &str, cx: &App) -> bool {
    active_overlay_matches(TransientOverlayKind::AutoSelect, Some(id), cx)
}

/// Closes whichever uncontrolled `Select::auto` dropdown is open, returning `true` if one was closed.
pub fn dismiss_active_select(cx: &mut App) -> bool {
    dismiss_active_overlay(TransientOverlayKind::AutoSelect, cx)
}

enum SelectOpenMode {
    Controlled { open: bool, mounted: Option<bool> },
    Auto,
}

/// Capsule pill dropdown with a floating rounded option sheet supporting descriptions and checkmarks.
#[derive(IntoElement)]
pub struct Select {
    id: SharedString,
    options: Vec<SelectOption>,
    selected_index: usize,
    mode: SelectOpenMode,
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
        Self::with_mode(
            id,
            options,
            selected_index,
            SelectOpenMode::Controlled {
                open,
                mounted: None,
            },
        )
    }

    /// Creates a self-managed dropdown whose open/close presence lives in GPUI keyed window state.
    pub fn auto(
        id: impl Into<SharedString>,
        options: Vec<SelectOption>,
        selected_index: usize,
    ) -> Self {
        Self::with_mode(id, options, selected_index, SelectOpenMode::Auto)
    }

    /// Creates a self-managed dropdown backed by parallel typed `values` and `options`.
    pub fn for_value<T: PartialEq + 'static>(
        id: impl Into<SharedString>,
        values: Vec<T>,
        options: Vec<SelectOption>,
        current: &T,
        on_select: impl Fn(&T, &mut Window, &mut App) + 'static,
    ) -> Self {
        let selected_index = values.iter().position(|v| v == current).unwrap_or(0);

        Self::auto(id, options, selected_index).on_select(move |&index, window, cx| {
            if let Some(value) = values.get(index) {
                on_select(value, window, cx);
            }
        })
    }

    fn with_mode(
        id: impl Into<SharedString>,
        options: Vec<SelectOption>,
        selected_index: usize,
        mode: SelectOpenMode,
    ) -> Self {
        Self {
            id: id.into(),
            options,
            selected_index,
            mode,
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

    define_setters!(@val
        align(SelectAlign) => align;
        compact(bool) => compact;
        open_upward(bool) => open_upward;
        min_width(Pixels) => min_width;
        priority(usize) => priority;
    );

    define_setters!(@opt menu_width(Pixels) => menu_width;);

    impl_leading_and_warn_setters!();

    pub fn mounted(mut self, mounted: bool) -> Self {
        if let SelectOpenMode::Controlled {
            mounted: ref mut slot,
            ..
        } = self.mode
        {
            *slot = Some(mounted);
        }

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
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (is_open, is_mounted, on_open_change) = match self.mode {
            SelectOpenMode::Controlled { open, mounted } => {
                (open, mounted.unwrap_or(open), self.on_open_change)
            }
            SelectOpenMode::Auto => {
                let state = window.use_keyed_state(
                    (ElementId::from(self.id.clone()), "select-auto-state"),
                    cx,
                    |_, _| AnimatedPresence::<()>::closed(),
                );

                let (open, mounted) = {
                    let g = state.read(cx);
                    (g.is_open(), g.is_mounted())
                };

                let (select_id, user_handler) = (self.id.clone(), self.on_open_change);

                let auto_handler: OpenChangeHandler = Rc::new(move |&next_open, window, cx| {
                    if next_open {
                        open_presence_overlay(
                            TransientOverlayKind::AutoSelect,
                            select_id.clone(),
                            &state,
                            (),
                            cx,
                        );
                    } else {
                        close_presence_overlay(TransientOverlayKind::AutoSelect, &state, cx);
                    }

                    if let Some(handler) = &user_handler {
                        handler(&next_open, window, cx);
                    }
                });

                (open, mounted, Some(auto_handler))
            }
        };

        let theme = cx.theme();
        let selected_opt = self.options.get(self.selected_index);
        let selected_label = selected_opt.map(|o| o.label.clone()).unwrap_or_default();
        let leading = self
            .leading
            .or_else(|| selected_opt.and_then(|o| o.leading.clone()));

        let trigger_left = h_stack(if self.compact { 5.0 } else { 8.0 })
            .min_w_0()
            .when_some(leading, |el, l| {
                el.child(l.render((13.0, 14.0), self.warn_highlight, self.disabled, theme))
            })
            .child(div().truncate().child(selected_label));

        let wrap_open = |target: bool| -> Option<OverlayAction> {
            on_open_change.as_ref().map(|h| {
                let h = Rc::clone(h);
                Rc::new(move |w: &mut Window, cx: &mut App| h(&target, w, cx)) as OverlayAction
            })
        };

        let trigger = dropdown_trigger_pill(
            self.id.clone(),
            is_open,
            self.disabled,
            self.compact,
            self.warn_highlight,
            self.min_width,
            None,
            trigger_left.into_any_element(),
            wrap_open(true),
            theme,
        )
        .when_some(self.tooltip, |t, builder| {
            t.tooltip(move |w, cx| builder(w, cx))
        });

        let root = aligned_dropdown_root(self.align).child(trigger);

        if !is_mounted || self.disabled {
            return root;
        }

        let menu_min_width = self.menu_width.unwrap_or_else(|| {
            if self.options.iter().any(|opt| opt.description.is_some()) {
                px(268.0)
            } else {
                self.min_width.max(px(172.0))
            }
        });

        let menu_debug_id = self.id.clone();

        let mut items_scroll = ScrollArea::bounded(
            (ElementId::from(self.id.clone()), "select-scroll"),
            select_menu_viewport_max_height(window),
        )
        .gap(px(2.0))
        .p(px(5.0));

        for (index, option) in self.options.into_iter().enumerate() {
            let is_selected = index == self.selected_index;

            let label_color = if option.warn_highlight {
                theme.warn
            } else {
                theme.fg_primary
            };

            let text_col = v_stack(2.0)
                .flex_min_w_0()
                .child(text_el(13.0, label_color, option.label).font_weight(FontWeight::MEDIUM))
                .when_some(option.description, |col, desc| {
                    col.child(text_el(12.0, theme.fg_muted, desc).line_height(px(16.0)))
                });

            let content = h_stack(8.0)
                .flex_min_w_0()
                .when_some(option.leading, |el, l| {
                    el.child(l.render((14.0, 15.0), option.warn_highlight, false, theme))
                })
                .child(text_col);

            let trailing_text_el = if let Some(label) = option.trailing_label {
                Some(text_el(11.5, theme.fg_muted, label).into_any_element())
            } else {
                option.trailing_mono.map(|mono| {
                    text_el(11.0, theme.fg_muted, mono)
                        .font_family(theme.mono_font_family.clone())
                        .into_any_element()
                })
            };

            let trailing =
                menu_trailing_with_check(8.0, trailing_text_el, is_selected.then_some(label_color));
            let item_debug_id = self.id.clone();

            let item = menu_option_row(
                (self.id.clone(), index),
                px(12.0),
                content,
                Some(trailing),
                is_selected.then_some(theme.bg_control),
                Some(theme.bg_control),
            )
            .debug_selector(move || format!("select-item:{item_debug_id}:{index}"))
            .py(px(8.0))
            .cursor_pointer()
            .when(is_open, |row| {
                let on_select = self.on_select.as_ref().map(Rc::clone);
                let on_close = on_open_change.as_ref().map(Rc::clone);

                row.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();

                    if let Some(handler) = &on_select {
                        handler(&index, window, cx);
                    }

                    if let Some(close) = &on_close {
                        close(&false, window, cx);
                    }
                })
            });

            items_scroll = items_scroll.child(item);
        }

        let menu = menu_popover_surface(theme, is_open, false, menu_min_width, wrap_open(false))
            .debug_selector(move || format!("select-menu:{menu_debug_id}"))
            .child(items_scroll);

        root.child(anchored_overlay(
            (ElementId::from(self.id), "select-sheet"),
            dropdown_placement(self.align, self.open_upward),
            is_open,
            self.priority,
            px(8.0),
            menu,
        ))
    }
}

fn render_split_color_dot(left: Hsla, right: Hsla, border_color: Hsla) -> Div {
    let half = div()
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
        );

    div()
        .relative()
        .size(px(14.0))
        .flex_shrink_0()
        .child(div().absolute().inset_0().rounded_full().bg(left))
        .child(half)
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded_full()
                .border_1()
                .border_color(border_color),
        )
}
