//! Pill split button pairing a primary action with a 1px divider and dropdown popover menu trigger.

use gpui::{
    Anchor, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window,
    div, point, px,
};

use crate::assets::IconName;
use crate::context_menu::ContextMenuItem;
use crate::icon::Icon;
use crate::popover_menu::PopoverMenu;
use crate::styled_ext::{UiSize, h_flex, h_stack};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

type MenuItemsBuilder = Box<dyn Fn(&mut Window, &mut App) -> Vec<ContextMenuItem> + 'static>;

struct SplitButtonMenu {
    id: SharedString,
    trigger_id: ElementId,
    trigger_debug_selector: Option<SharedString>,
    min_width: Pixels,
    items: MenuItemsBuilder,
}

/// Pill-shaped split button with a primary left button, 1px hairline separator, and trailing
/// dropdown chevron opening a [`PopoverMenu`].
#[derive(IntoElement)]
pub struct SplitButton {
    id: ElementId,
    label: SharedString,
    size: UiSize,
    icon: Option<IconName>,
    debug_selector: Option<DebugSelectorFn>,
    primary_debug_selector: Option<DebugSelectorFn>,
    on_click: Option<ClickHandler>,
    menu: Option<SplitButtonMenu>,
}

impl SplitButton {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            size: UiSize::Md,
            icon: None,
            debug_selector: None,
            primary_debug_selector: None,
            on_click: None,
            menu: None,
        }
    }

    pub fn size(mut self, size: UiSize) -> Self {
        self.size = size;
        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Attaches a debug selector to the outer split button container.
    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    /// Attaches a debug selector to the primary action half of the split button.
    pub fn primary_debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.primary_debug_selector = Some(Box::new(selector));
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    /// Configures the trailing chevron dropdown menu and its item builder.
    pub fn menu(
        mut self,
        menu_id: impl Into<SharedString>,
        trigger_id: impl Into<ElementId>,
        items: impl Fn(&mut Window, &mut App) -> Vec<ContextMenuItem> + 'static,
    ) -> Self {
        self.menu = Some(SplitButtonMenu {
            id: menu_id.into(),
            trigger_id: trigger_id.into(),
            trigger_debug_selector: None,
            min_width: px(220.0),
            items: Box::new(items),
        });

        self
    }

    pub fn menu_trigger_debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        if let Some(menu) = &mut self.menu {
            menu.trigger_debug_selector = Some(selector.into());
        }
        self
    }

    pub fn menu_min_width(mut self, width: Pixels) -> Self {
        if let Some(menu) = &mut self.menu {
            menu.min_width = width;
        }
        self
    }
}

impl RenderOnce for SplitButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (split_bg, split_hover_bg) = (theme.bg_control, theme.bg_control_hover);
        let (split_fg, split_hover_fg) = (theme.fg_secondary, theme.fg_primary);
        let split_height = self.size.height();
        let has_menu = self.menu.is_some();

        let mut primary = h_stack(6.0)
            .id(self.id)
            .group("split-btn-primary")
            .h_full()
            .pl(px(14.0))
            .pr(px(if has_menu { 11.0 } else { 14.0 }))
            .cursor_pointer()
            .text_size(self.size.text_size())
            .font_weight(FontWeight::MEDIUM)
            .text_color(split_fg)
            .hover(move |s| s.bg(split_hover_bg).text_color(split_hover_fg));

        primary = if has_menu {
            primary.rounded_l_full()
        } else {
            primary.rounded_full()
        };

        if let Some(selector) = self.primary_debug_selector {
            primary = primary.debug_selector(selector);
        }

        if let Some(icon) = self.icon {
            primary = primary.child(
                Icon::new(icon)
                    .size(self.size.icon_size())
                    .color(split_fg)
                    .group_hover_color("split-btn-primary", split_hover_fg),
            );
        }

        primary = primary.child(self.label);

        if let Some(handler) = self.on_click {
            primary = primary.on_click(move |ev, window, cx| handler(ev, window, cx));
        }

        let mut root = h_flex().h(split_height).rounded_full().bg(split_bg);

        if let Some(selector) = self.debug_selector {
            root = root.debug_selector(selector);
        }

        root = root.child(primary);

        if let Some(menu) = self.menu {
            let trigger_id = menu.trigger_id;
            let trigger_debug = menu.trigger_debug_selector;
            let items = menu.items;

            let popover = PopoverMenu::new(menu.id)
                .attach(Anchor::BottomRight)
                .anchor(Anchor::TopRight)
                .offset(point(px(0.0), px(4.0)))
                .min_width(menu.min_width)
                .trigger_with_open(move |is_open, _, cx| {
                    let t = cx.theme();

                    let mut trigger =
                        h_flex()
                            .id(trigger_id.clone())
                            .justify_center()
                            .h(split_height)
                            .pl(px(8.0))
                            .pr(px(10.0))
                            .rounded_r_full()
                            .bg(if is_open {
                                t.bg_control_hover
                            } else {
                                Hsla::transparent_black()
                            })
                            .cursor_pointer()
                            .hover(move |s| s.bg(split_hover_bg))
                            .child(Icon::new(IconName::ChevronDown).size(px(14.0)).color(
                                if is_open {
                                    t.fg_primary
                                } else {
                                    t.fg_secondary
                                },
                            ));

                    if let Some(sel) = trigger_debug.clone() {
                        trigger = trigger.debug_selector(move || sel.to_string());
                    }

                    trigger
                })
                .items(move |window, cx| items(window, cx));

            root = root
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(16.0))
                        .bg(theme.border_subtle)
                        .flex_shrink_0(),
                )
                .child(popover);
        }

        root
    }
}
