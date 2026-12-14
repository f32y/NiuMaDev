use std::rc::Rc;

use gpui::{
    Anchor, App, Bounds, FontWeight, InteractiveElement, IntoElement, Modifiers, MouseButton,
    OperatingSystem, ParentElement, Pixels, Point, RenderOnce, SharedString, Styled, Window,
    anchored, deferred, div, point, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::labels::ActiveUiLabels;
use crate::overlay_host::OVERLAY_PRIORITY_CONTEXT_MENU;
use crate::overlay_transition::{OverlayMotion, overlay_surface_transition};
use crate::popover_menu::{popover_motion_params, popover_surface_div};
use crate::theme::ActiveTheme;

type ActionHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Returns `true` when `os`'s primary shortcut modifier is held
/// (`Cmd` / `platform` on macOS, `Ctrl` on Windows and Linux).
pub const fn is_primary_modifier(mods: Modifiers, os: OperatingSystem) -> bool {
    if matches!(os, OperatingSystem::Mac) {
        mods.platform
    } else {
        mods.control
    }
}

/// Formats a primary-modifier shortcut label for `os`
/// (for example `⌘C` on macOS, `Ctrl+C` on Windows and Linux).
pub fn primary_shortcut_label(key: &str, os: OperatingSystem) -> SharedString {
    if matches!(os, OperatingSystem::Mac) {
        SharedString::from(format!("⌘{key}"))
    } else {
        SharedString::from(format!("Ctrl+{key}"))
    }
}

pub(crate) struct TextEditContextMenuParams {
    pub menu_id: &'static str,
    pub item_id_prefix: &'static str,
    pub position: Point<Pixels>,
    pub transition_key: u64,
    pub can_cut: bool,
    pub can_copy: bool,
    pub can_paste: bool,
    pub can_select_all: bool,
    pub on_cut: ActionHandler,
    pub on_copy: ActionHandler,
    pub on_paste: ActionHandler,
    pub on_select_all: ActionHandler,
    pub on_dismiss: ActionHandler,
}

pub(crate) fn build_text_edit_context_menu(
    params: TextEditContextMenuParams,
    cx: &App,
) -> ContextMenu {
    let prefix = params.item_id_prefix;
    let on_cut = params.on_cut;
    let on_copy = params.on_copy;
    let on_paste = params.on_paste;
    let on_select_all = params.on_select_all;
    let on_dismiss = params.on_dismiss;

    let labels = cx.ui_labels();
    let os = cx.platform_info().os;

    let items = vec![
        ContextMenuItem::action(labels.menu_cut.clone(), move |window, cx| {
            on_cut(window, cx);
        })
        .with_shortcut(primary_shortcut_label("X", os))
        .with_debug_selector(format!("{prefix}-cut"))
        .disabled(!params.can_cut),
        ContextMenuItem::action(labels.menu_copy.clone(), move |window, cx| {
            on_copy(window, cx);
        })
        .with_shortcut(primary_shortcut_label("C", os))
        .with_debug_selector(format!("{prefix}-copy"))
        .disabled(!params.can_copy),
        ContextMenuItem::action(labels.menu_paste.clone(), move |window, cx| {
            on_paste(window, cx);
        })
        .with_shortcut(primary_shortcut_label("V", os))
        .with_debug_selector(format!("{prefix}-paste"))
        .disabled(!params.can_paste),
        ContextMenuItem::Separator,
        ContextMenuItem::action(labels.menu_select_all.clone(), move |window, cx| {
            on_select_all(window, cx);
        })
        .with_shortcut(primary_shortcut_label("A", os))
        .with_debug_selector(format!("{prefix}-select-all"))
        .disabled(!params.can_select_all),
    ];

    ContextMenu::new(params.menu_id, params.position, items)
        .min_width(px(176.0))
        .transition_key(params.transition_key)
        .on_dismiss(move |window, cx| {
            on_dismiss(window, cx);
        })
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
        on_click: Option<ActionHandler>,
    },
    Section(SharedString),
    Separator,
}

impl ContextMenuItem {
    pub fn action(
        label: impl Into<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self::action_inner(label.into(), Rc::new(on_click))
    }

    #[inline(never)]
    fn action_inner(label: SharedString, on_click: ActionHandler) -> Self {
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

    pub fn with_debug_selector(self, selector: impl Into<SharedString>) -> Self {
        self.with_debug_selector_inner(selector.into())
    }

    #[inline(never)]
    fn with_debug_selector_inner(mut self, selector: SharedString) -> Self {
        if let Self::Action {
            debug_selector: slot,
            ..
        } = &mut self
        {
            *slot = Some(selector);
        }

        self
    }

    pub fn with_icon(mut self, icon: IconName) -> Self {
        if let Self::Action { icon: slot, .. } = &mut self {
            *slot = Some(ContextMenuIcon::Lucide(icon));
        }

        self
    }

    pub fn with_badge(self, badge: impl Into<SharedString>) -> Self {
        self.with_badge_inner(badge.into())
    }

    #[inline(never)]
    fn with_badge_inner(mut self, badge: SharedString) -> Self {
        if let Self::Action { badge: slot, .. } = &mut self {
            *slot = Some(badge);
        }

        self
    }

    pub fn with_shortcut(self, shortcut: impl Into<SharedString>) -> Self {
        self.with_shortcut_inner(shortcut.into())
    }

    #[inline(never)]
    fn with_shortcut_inner(mut self, shortcut: SharedString) -> Self {
        if let Self::Action { shortcut: slot, .. } = &mut self {
            *slot = Some(shortcut);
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

#[derive(Clone, Copy)]
enum ContextMenuPlacement {
    Position(Point<Pixels>),
    Attached {
        target: Bounds<Pixels>,
        corner: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
    },
}

/// Floating context menu anchored at a window coordinate or attached to a trigger's bounds.
#[derive(IntoElement)]
pub struct ContextMenu {
    id: SharedString,
    placement: ContextMenuPlacement,
    items: Vec<ContextMenuItem>,
    min_width: Pixels,
    open: bool,
    transition_key: u64,
    on_dismiss: Option<ActionHandler>,
}

impl ContextMenu {
    pub fn new(
        id: impl Into<SharedString>,
        position: Point<Pixels>,
        items: Vec<ContextMenuItem>,
    ) -> Self {
        Self::new_inner(id.into(), position, items)
    }

    #[inline(never)]
    fn new_inner(id: SharedString, position: Point<Pixels>, items: Vec<ContextMenuItem>) -> Self {
        Self {
            id,
            placement: ContextMenuPlacement::Position(position),
            items,
            min_width: px(196.0),
            open: true,
            transition_key: 0,
            on_dismiss: None,
        }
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
        Self::attached_inner(id.into(), target, corner, anchor, offset, items)
    }

    #[inline(never)]
    fn attached_inner(
        id: SharedString,
        target: Bounds<Pixels>,
        corner: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
        items: Vec<ContextMenuItem>,
    ) -> Self {
        Self {
            id,
            placement: ContextMenuPlacement::Attached {
                target,
                corner,
                anchor,
                offset,
            },
            items,
            min_width: px(196.0),
            open: true,
            transition_key: 0,
            on_dismiss: None,
        }
    }

    pub fn min_width(mut self, width: Pixels) -> Self {
        self.min_width = width;

        self
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;

        self
    }

    pub fn transition_key(mut self, key: u64) -> Self {
        self.transition_key = key;

        self
    }

    pub fn on_dismiss(self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss_rc(Rc::new(handler))
    }

    #[inline(never)]
    fn on_dismiss_rc(mut self, handler: ActionHandler) -> Self {
        self.on_dismiss = Some(handler);

        self
    }
}

impl RenderOnce for ContextMenu {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.bg_control;
        let danger_hover_bg = theme.danger_soft;

        let mut menu = popover_surface_div(theme)
            .flex()
            .flex_col()
            .gap(px(2.0))
            .min_w(self.min_width)
            .p(px(5.0));

        if self.open {
            let debug_id = self.id.clone();

            menu = menu
                .debug_selector(move || debug_id.to_string())
                .occlude()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .on_mouse_down(MouseButton::Right, |_event, _window, cx| {
                    cx.stop_propagation();
                });

            if let Some(dismiss) = self.on_dismiss.as_ref().map(Rc::clone) {
                menu = menu.on_mouse_down_out(move |_event, window, cx| dismiss(window, cx));
            }
        }

        for (index, item) in self.items.into_iter().enumerate() {
            match item {
                ContextMenuItem::Separator => {
                    menu = menu.child(
                        div()
                            .w_full()
                            .h(px(1.0))
                            .my(px(3.0))
                            .bg(theme.border_subtle),
                    );
                }
                ContextMenuItem::Section(title) => {
                    menu = menu.child(
                        div()
                            .px(px(10.0))
                            .pt(px(6.0))
                            .pb(px(3.0))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_muted)
                            .child(title),
                    );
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
                    let fg = if danger {
                        theme.danger
                    } else {
                        theme.fg_primary
                    };

                    let icon_color = if danger { theme.danger } else { theme.fg_muted };

                    let row_hover = if danger { danger_hover_bg } else { hover_bg };

                    let mut left = div().flex().items_center().gap(px(8.0)).min_w_0();

                    if let Some(ContextMenuIcon::Lucide(icon_name)) = icon {
                        left = left.child(Icon::new(icon_name).size(px(14.0)).color(icon_color));
                    }

                    left = left.child(div().text_size(px(13.0)).text_color(fg).child(label));

                    let mut row = div()
                        .id((self.id.clone(), index))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(16.0))
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(8.0))
                        .child(left);

                    if let Some(selector) = debug_selector {
                        row = row.debug_selector(move || selector.to_string());
                    }

                    if badge.is_some() || shortcut.is_some() {
                        let mut trailing = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

                        if let Some(badge_text) = badge {
                            trailing = trailing.child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded_full()
                                    .bg(theme.bg_control)
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_muted)
                                    .child(badge_text),
                            );
                        }

                        if let Some(shortcut_text) = shortcut {
                            trailing = trailing.child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.fg_muted)
                                    .child(shortcut_text),
                            );
                        }

                        row = row.child(trailing);
                    }

                    if disabled {
                        row = row.opacity(0.45);
                    } else if self.open {
                        let dismiss = self.on_dismiss.as_ref().map(Rc::clone);

                        row = row
                            .cursor_pointer()
                            .hover(move |s| s.bg(row_hover))
                            .on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                                cx.stop_propagation();

                                if let Some(handler) = &on_click {
                                    handler(window, cx);
                                }

                                if let Some(dismiss_fn) = &dismiss {
                                    dismiss_fn(window, cx);
                                }
                            });
                    }

                    menu = menu.child(row);
                }
            }
        }

        let (pivot, anim_offset_y) = match self.placement {
            ContextMenuPlacement::Position(_) => (point(0.0, 0.0), px(-4.0)),
            ContextMenuPlacement::Attached { anchor, .. } => popover_motion_params(anchor),
        };

        let animated_menu = overlay_surface_transition(
            (
                gpui::ElementId::from((self.id, self.transition_key as usize)),
                "menu",
            ),
            self.open,
            OverlayMotion::popover(pivot, anim_offset_y),
            menu,
        );

        let positioned = match self.placement {
            ContextMenuPlacement::Position(position) => anchored()
                .position(position)
                .anchor(Anchor::TopLeft)
                .snap_to_window_with_margin(px(8.0))
                .child(animated_menu),
            ContextMenuPlacement::Attached {
                target,
                corner,
                anchor,
                offset,
            } => anchored()
                .attach(target, corner)
                .anchor(anchor)
                .offset(offset)
                .snap_to_window_with_margin(px(8.0))
                .child(animated_menu),
        };

        deferred(positioned).with_priority(OVERLAY_PRIORITY_CONTEXT_MENU)
    }
}
