use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, Bounds, ElementId, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, Pixels, Point, RenderOnce, SharedString, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::labels::ActiveUiLabels;
use crate::menu_chrome::{
    menu_option_row, menu_pill_badge, menu_popover_surface, menu_section_header,
};
use crate::overlay_host::{
    OVERLAY_PRIORITY_CONTEXT_MENU, OVERLAY_PRIORITY_SUBMODAL_SELECT, OverlayAction,
    OverlayPlacement, anchored_overlay, transient_popover_surface,
};
use crate::shortcut::primary_shortcut_label;
use crate::styled_ext::{DISABLED_OPACITY, h_stack, text_el, v_stack};
use crate::theme::ActiveTheme;

pub(crate) struct TextEditContextMenuParams {
    pub menu_id: &'static str,
    pub item_id_prefix: &'static str,
    pub position: Point<Pixels>,
    pub transition_key: u64,
    pub can_cut: bool,
    pub can_copy: bool,
    pub can_paste: bool,
    pub can_select_all: bool,
    pub on_cut: OverlayAction,
    pub on_copy: OverlayAction,
    pub on_paste: OverlayAction,
    pub on_select_all: OverlayAction,
    pub on_dismiss: OverlayAction,
}

pub(crate) fn build_text_edit_context_menu(
    params: TextEditContextMenuParams,
    cx: &App,
) -> ContextMenu {
    let (prefix, labels, os, on_dismiss) = (
        params.item_id_prefix,
        cx.ui_labels(),
        cx.platform_info().os,
        params.on_dismiss,
    );

    let mk = |label: SharedString, key: &str, suffix: &str, enabled: bool, f: OverlayAction| {
        ContextMenuItem::action(label, move |window, cx| f(window, cx))
            .with_shortcut(primary_shortcut_label(key, os))
            .with_debug_selector(format!("{prefix}-{suffix}"))
            .disabled(!enabled)
    };

    let items = vec![
        mk(
            labels.menu_cut.clone(),
            "X",
            "cut",
            params.can_cut,
            params.on_cut,
        ),
        mk(
            labels.menu_copy.clone(),
            "C",
            "copy",
            params.can_copy,
            params.on_copy,
        ),
        mk(
            labels.menu_paste.clone(),
            "V",
            "paste",
            params.can_paste,
            params.on_paste,
        ),
        ContextMenuItem::Separator,
        mk(
            labels.menu_select_all.clone(),
            "A",
            "select-all",
            params.can_select_all,
            params.on_select_all,
        ),
    ];

    ContextMenu::new(params.menu_id, params.position, items)
        .min_width(px(176.0))
        .priority(OVERLAY_PRIORITY_SUBMODAL_SELECT)
        .transition_key(params.transition_key)
        .on_dismiss(move |window, cx| on_dismiss(window, cx))
}

#[derive(Clone, Debug)]
pub enum ContextMenuIcon {
    Lucide(IconName),
}

pub enum ContextMenuItem {
    Action {
        label: SharedString,
        icon: Option<ContextMenuIcon>,
        badge: Option<SharedString>,
        shortcut: Option<SharedString>,
        debug_selector: Option<SharedString>,
        danger: bool,
        disabled: bool,
        on_click: Option<OverlayAction>,
    },
    Section(SharedString),
    Separator,
}

macro_rules! action_str_setters {
    ($($name:ident => $inner:ident($field:ident);)*) => {
        $(
            pub fn $name(self, value: impl Into<SharedString>) -> Self {
                self.$inner(value.into())
            }

            #[inline(never)]
            fn $inner(mut self, value: SharedString) -> Self {
                if let Self::Action { $field: slot, .. } = &mut self {
                    *slot = Some(value);
                }
                self
            }
        )*
    };
}

impl ContextMenuItem {
    pub fn action(
        label: impl Into<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self::action_inner(label.into(), Rc::new(on_click))
    }

    #[inline(never)]
    fn action_inner(label: SharedString, on_click: OverlayAction) -> Self {
        Self::Action {
            label,
            icon: None,
            badge: None,
            shortcut: None,
            debug_selector: None,
            danger: false,
            disabled: false,
            on_click: Some(on_click),
        }
    }

    action_str_setters!(
        with_debug_selector => with_debug_selector_inner(debug_selector);
        with_badge => with_badge_inner(badge);
        with_shortcut => with_shortcut_inner(shortcut);
    );

    pub fn with_icon(mut self, icon: IconName) -> Self {
        if let Self::Action { icon: slot, .. } = &mut self {
            *slot = Some(ContextMenuIcon::Lucide(icon));
        }

        self
    }

    pub fn danger(mut self) -> Self {
        if let Self::Action { danger, .. } = &mut self {
            *danger = true;
        }

        self
    }

    pub fn disabled(mut self, is_disabled: bool) -> Self {
        if let Self::Action { disabled, .. } = &mut self {
            *disabled = is_disabled;
        }

        self
    }

    pub fn section(label: impl Into<SharedString>) -> Self {
        Self::Section(label.into())
    }
}

/// Floating context menu anchored at a window coordinate or attached to a trigger's bounds.
#[derive(IntoElement)]
pub struct ContextMenu {
    id: SharedString,
    placement: OverlayPlacement,
    header: Option<AnyElement>,
    items: Vec<ContextMenuItem>,
    min_width: Pixels,
    width: Option<Pixels>,
    priority: usize,
    open: bool,
    transition_key: u64,
    on_dismiss: Option<OverlayAction>,
}

impl ContextMenu {
    pub fn new(
        id: impl Into<SharedString>,
        position: Point<Pixels>,
        items: Vec<ContextMenuItem>,
    ) -> Self {
        Self::with_placement(id.into(), OverlayPlacement::Point(position), items)
    }

    /// Attaches the menu's `anchor` corner to `corner` of `target`, automatically flipping
    /// to the opposite side if the preferred side overflows the window.
    pub fn attached(
        id: impl Into<SharedString>,
        target: Bounds<Pixels>,
        corner: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
        items: Vec<ContextMenuItem>,
    ) -> Self {
        Self::with_placement(
            id.into(),
            OverlayPlacement::Attached {
                target,
                corner,
                anchor,
                offset,
            },
            items,
        )
    }

    #[inline(never)]
    fn with_placement(
        id: SharedString,
        placement: OverlayPlacement,
        items: Vec<ContextMenuItem>,
    ) -> Self {
        Self {
            id,
            placement,
            header: None,
            items,
            min_width: px(196.0),
            width: None,
            priority: OVERLAY_PRIORITY_CONTEXT_MENU,
            open: true,
            transition_key: 0,
            on_dismiss: None,
        }
    }

    define_setters!(@val
        min_width(Pixels) => min_width;
        priority(usize) => priority;
        open(bool) => open;
        transition_key(u64) => transition_key;
    );

    define_setters!(@opt
        width(Pixels) => width;
    );

    /// Renders a full-bleed custom header block at the top of the menu above the padded items list.
    pub fn header(mut self, header: impl IntoElement) -> Self {
        self.header = Some(header.into_any_element());
        self
    }

    pub fn on_dismiss(self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss_rc(Rc::new(handler))
    }

    #[inline(never)]
    fn on_dismiss_rc(mut self, handler: OverlayAction) -> Self {
        self.on_dismiss = Some(handler);
        self
    }
}

impl RenderOnce for ContextMenu {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let debug_id = self.id.clone();

        let mut items_container = if self.header.is_some() {
            v_stack(2.0).p(px(5.0))
        } else {
            menu_popover_surface(
                theme,
                self.open,
                true,
                self.min_width,
                self.on_dismiss.as_ref().map(Rc::clone),
            )
        };

        for (index, item) in self.items.into_iter().enumerate() {
            items_container = match item {
                ContextMenuItem::Separator => items_container.child(
                    div()
                        .w_full()
                        .h(px(1.0))
                        .my(px(3.0))
                        .bg(theme.border_subtle),
                ),
                ContextMenuItem::Section(title) => {
                    items_container.child(menu_section_header(title, theme).pt(px(6.0)).pb(px(3.0)))
                }
                ContextMenuItem::Action {
                    label,
                    icon,
                    badge,
                    shortcut,
                    debug_selector,
                    danger,
                    disabled,
                    on_click,
                } => {
                    let (fg, icon_color, hover_bg) = if danger {
                        (theme.danger, theme.danger, theme.danger_soft)
                    } else {
                        (theme.fg_primary, theme.fg_muted, theme.bg_control)
                    };

                    let left = h_stack(8.0)
                        .min_w_0()
                        .when_some(icon, |l, ContextMenuIcon::Lucide(name)| {
                            l.child(Icon::new(name).size(px(14.0)).color(icon_color))
                        })
                        .child(text_el(13.0, fg, label));

                    let trailing = (badge.is_some() || shortcut.is_some()).then(|| {
                        h_stack(6.0)
                            .flex_shrink_0()
                            .when_some(badge, |t, b| {
                                t.child(
                                    menu_pill_badge(b, theme.bg_control, px(10.5), px(1.5), theme)
                                        .font_weight(FontWeight::MEDIUM),
                                )
                            })
                            .when_some(shortcut, |t, s| t.child(text_el(11.5, theme.fg_muted, s)))
                    });

                    let interactive = !disabled && self.open;
                    let dismiss = self.on_dismiss.as_ref().map(Rc::clone);

                    let row = menu_option_row(
                        (self.id.clone(), index),
                        px(16.0),
                        left,
                        trailing,
                        None,
                        interactive.then_some(hover_bg),
                    )
                    .py(px(7.0))
                    .when_some(debug_selector, |r, sel| {
                        r.debug_selector(move || sel.to_string())
                    })
                    .when(disabled, |r| r.opacity(DISABLED_OPACITY))
                    .when(interactive, |r| {
                        r.cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                cx.stop_propagation();

                                if let Some(handler) = &on_click {
                                    handler(window, cx);
                                }

                                if let Some(dismiss_fn) = &dismiss {
                                    dismiss_fn(window, cx);
                                }
                            })
                    });

                    items_container.child(row)
                }
            };
        }

        let mut menu = if let Some(header) = self.header {
            transient_popover_surface(
                theme,
                self.open,
                true,
                self.on_dismiss.as_ref().map(Rc::clone),
            )
            .flex()
            .flex_col()
            .min_w(self.min_width)
            .child(header)
            .child(items_container)
        } else {
            items_container
        };

        if let Some(width) = self.width {
            menu = menu.w(width);
        }

        menu = menu.when(self.open, |m| {
            m.debug_selector(move || debug_id.to_string())
        });

        anchored_overlay(
            (
                ElementId::from((self.id, self.transition_key as usize)),
                "menu",
            ),
            self.placement,
            self.open,
            self.priority,
            px(8.0),
            menu,
        )
    }
}
