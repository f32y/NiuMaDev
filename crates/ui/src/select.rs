use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, AnyView, App, CursorStyle, Div, ElementId, Entity, FontWeight, Global,
    Hsla, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, RenderOnce,
    SharedString, StatefulInteractiveElement, Styled, WeakEntity, Window, anchored, deferred, div,
    point, px, svg,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::overlay_host::OVERLAY_PRIORITY_SELECT;
use crate::overlay_transition::{AnimatedPresence, OverlayMotion, overlay_surface_transition};
use crate::popover_menu::popover_surface_div;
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

impl SelectLeading {
    fn render(
        self,
        icon_size: Pixels,
        svg_size: Pixels,
        icon_color: Hsla,
        svg_color: Hsla,
        border_color: Hsla,
    ) -> AnyElement {
        match self {
            Self::Icon(icon) => Icon::new(icon)
                .size(icon_size)
                .color(icon_color)
                .into_any_element(),
            Self::SvgPath(path) => svg()
                .path(path)
                .size(svg_size)
                .flex_shrink_0()
                .text_color(svg_color)
                .into_any_element(),
            Self::ColorDot(color) => render_color_dot(color, border_color).into_any_element(),
            Self::SplitColorDot(left, right) => {
                render_split_color_dot(left, right, border_color).into_any_element()
            }
        }
    }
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

#[derive(Default)]
struct UncontrolledSelectState {
    presence: AnimatedPresence<()>,
}

#[derive(Default)]
pub(crate) struct ActiveAutoSelect {
    active: Option<(SharedString, WeakEntity<UncontrolledSelectState>)>,
}

impl Global for ActiveAutoSelect {}

/// Returns whether any uncontrolled `Select::auto` dropdown is currently open.
pub fn has_active_select(cx: &App) -> bool {
    cx.try_global::<ActiveAutoSelect>()
        .and_then(|slot| slot.active.as_ref())
        .and_then(|(_, weak)| weak.upgrade())
        .is_some_and(|entity| entity.read(cx).presence.is_open())
}

/// Returns whether the uncontrolled `Select::auto` with the given `id` is currently open.
pub fn is_select_open(id: &str, cx: &App) -> bool {
    cx.try_global::<ActiveAutoSelect>()
        .and_then(|slot| slot.active.as_ref())
        .filter(|(active_id, _)| active_id.as_ref() == id)
        .and_then(|(_, weak)| weak.upgrade())
        .is_some_and(|entity| entity.read(cx).presence.is_open())
}

/// Closes whichever uncontrolled `Select::auto` dropdown is open, returning `true` if one was closed.
pub fn dismiss_active_select(cx: &mut App) -> bool {
    let active = cx
        .try_global::<ActiveAutoSelect>()
        .and_then(|slot| slot.active.as_ref())
        .map(|(_, weak)| weak.clone());

    let Some(weak) = active else {
        return false;
    };

    cx.default_global::<ActiveAutoSelect>().active = None;

    let Some(entity) = weak.upgrade() else {
        return false;
    };

    entity.update(cx, |state, cx| {
        if !state.presence.is_open() {
            return false;
        }

        state.presence.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |state| &mut state.presence,
            cx,
        );

        true
    })
}

fn open_auto_select(id: SharedString, state: &Entity<UncontrolledSelectState>, cx: &mut App) {
    let previous = cx
        .default_global::<ActiveAutoSelect>()
        .active
        .replace((id, state.downgrade()));

    if let Some((_, prev_weak)) = previous
        && let Some(prev_entity) = prev_weak.upgrade()
        && prev_entity.entity_id() != state.entity_id()
    {
        prev_entity.update(cx, |prev, cx| {
            prev.presence.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                |prev| &mut prev.presence,
                cx,
            );
        });
    }

    state.update(cx, |state, cx| {
        state.presence.open((), cx);
    });
}

fn close_auto_select(state: &Entity<UncontrolledSelectState>, cx: &mut App) {
    let target_id = state.entity_id();

    if cx.has_global::<ActiveAutoSelect>() {
        let slot = cx.default_global::<ActiveAutoSelect>();

        if slot
            .active
            .as_ref()
            .is_some_and(|(_, weak)| weak.entity_id() == target_id)
        {
            slot.active = None;
        }
    }

    state.update(cx, |state, cx| {
        state.presence.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |state| &mut state.presence,
            cx,
        );
    });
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
        let selected_index = values
            .iter()
            .position(|value| value == current)
            .unwrap_or(0);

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
                    |_window, _cx| UncontrolledSelectState::default(),
                );

                let (open, mounted) = {
                    let guard = state.read(cx);
                    (guard.presence.is_open(), guard.presence.is_mounted())
                };

                let select_id = self.id.clone();
                let user_handler = self.on_open_change;

                let auto_handler: OpenChangeHandler = Rc::new(move |&next_open, window, cx| {
                    if next_open {
                        open_auto_select(select_id.clone(), &state, cx);
                    } else {
                        close_auto_select(&state, cx);
                    }

                    if let Some(handler) = &user_handler {
                        handler(&next_open, window, cx);
                    }
                });

                (open, mounted, Some(auto_handler))
            }
        };

        let theme = cx.theme();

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
            if is_open {
                theme.bg_control
            } else {
                Hsla::transparent_black()
            }
        } else if is_open {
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

        if let Some(leading) = effective_leading {
            let icon_color = if !self.disabled && self.warn_highlight {
                theme.warn
            } else {
                theme.fg_muted
            };

            let svg_color = if self.disabled {
                theme.fg_muted
            } else {
                theme.fg_primary
            };

            trigger_left = trigger_left.child(leading.render(
                px(13.0),
                px(14.0),
                icon_color,
                svg_color,
                theme.border_strong,
            ));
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

            if !is_open && let Some(on_open_change) = on_open_change.as_ref().map(Rc::clone) {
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

        if is_mounted && !self.disabled {
            let menu_min_width = self.menu_width.unwrap_or_else(|| {
                if self.options.iter().any(|opt| opt.description.is_some()) {
                    px(268.0)
                } else {
                    self.min_width.max(px(172.0))
                }
            });

            let row_hover_bg = theme.bg_control;
            let menu_debug_id = self.id.clone();

            let mut menu = popover_surface_div(theme)
                .debug_selector(move || format!("select-menu:{menu_debug_id}"))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .min_w(menu_min_width)
                .p(px(5.0));

            if is_open {
                menu = menu
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                        cx.stop_propagation();
                    });

                if let Some(on_dismiss) = on_open_change.as_ref().map(Rc::clone) {
                    menu = menu.on_mouse_down_out(move |_event, window, cx| {
                        on_dismiss(&false, window, cx);
                    });
                }
            }

            for (index, option) in self.options.into_iter().enumerate() {
                let is_selected = index == self.selected_index;
                let on_select = self.on_select.as_ref().map(Rc::clone);
                let on_close = on_open_change.as_ref().map(Rc::clone);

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

                if let Some(leading) = option.leading {
                    let icon_color = if option.warn_highlight {
                        theme.warn
                    } else {
                        theme.fg_muted
                    };

                    content = content.child(leading.render(
                        px(14.0),
                        px(15.0),
                        icon_color,
                        theme.fg_primary,
                        theme.border_strong,
                    ));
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

                let item_debug_id = self.id.clone();

                let mut item = div()
                    .id((self.id.clone(), index))
                    .debug_selector(move || format!("select-item:{item_debug_id}:{index}"))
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

                if is_open {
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

            root = root.child(render_anchored_dropdown_sheet(
                (ElementId::from(self.id), "select-sheet"),
                self.align,
                self.open_upward,
                is_open,
                self.priority,
                menu,
            ));
        }

        root
    }
}

/// Wraps a dropdown sheet surface in a zero-size anchor, deferred overlay layer, and popover motion.
pub(crate) fn render_anchored_dropdown_sheet(
    transition_id: impl Into<ElementId>,
    align: SelectAlign,
    open_upward: bool,
    is_open: bool,
    priority: usize,
    sheet: impl IntoElement,
) -> Div {
    let (corner, pivot, offset_y, anim_offset_y) = match (align, open_upward) {
        (SelectAlign::Left, false) => (Anchor::TopLeft, point(0.0, 0.0), px(6.0), px(-4.0)),
        (SelectAlign::Right, false) => (Anchor::TopRight, point(1.0, 0.0), px(6.0), px(-4.0)),
        (SelectAlign::Left, true) => (Anchor::BottomLeft, point(0.0, 1.0), px(-34.0), px(4.0)),
        (SelectAlign::Right, true) => (Anchor::BottomRight, point(1.0, 1.0), px(-34.0), px(4.0)),
    };

    let animated_menu = overlay_surface_transition(
        transition_id,
        is_open,
        OverlayMotion::popover(pivot, anim_offset_y),
        sheet,
    );

    div().relative().size_0().child(
        deferred(
            anchored()
                .anchor(corner)
                .offset(point(px(0.0), offset_y))
                .snap_to_window_with_margin(px(8.0))
                .child(animated_menu),
        )
        .with_priority(priority),
    )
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
