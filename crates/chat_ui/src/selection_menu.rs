//! Floating `SelectionMenu` toolbar and `LinkMenu` popover for transcript selections and links.

use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, Bounds, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, Window, anchored, deferred, div, point, px,
};
use nmd_ui::{
    ActiveTheme, ContextMenu, ContextMenuItem, Icon, IconName, OVERLAY_PRIORITY_POPOVER,
    OverlayMotion, overlay_surface_transition, primary_shortcut_label, tr,
};

use crate::selection::DetectedTarget;

const SELECTION_MENU_EST_HEIGHT_PX: f32 = 38.0;
const SELECTION_MENU_GAP_PX: f32 = 8.0;
const LINK_MENU_WIDTH_PX: f32 = 292.0;

pub type SelectionMenuAction = Rc<dyn Fn(&mut Window, &mut App)>;

/// State describing an open Markdown link menu anchored to a clicked inline link.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkMenuState {
    pub target: DetectedTarget,
    pub relative_path: Option<SharedString>,
    pub anchor_bounds: Bounds<Pixels>,
}

/// Handlers invoked by the floating `SelectionMenu` toolbar.
pub struct SelectionMenuCallbacks {
    pub on_copy: SelectionMenuAction,
    pub on_quote: SelectionMenuAction,
    pub on_send_to_terminal: Option<SelectionMenuAction>,
    pub on_open_file: Option<SelectionMenuAction>,
    pub on_add_reference: Option<SelectionMenuAction>,
    pub on_open_url: Option<SelectionMenuAction>,
}

/// Handlers invoked by the floating `LinkMenu` popover.
pub struct LinkMenuCallbacks {
    pub on_open_default: SelectionMenuAction,
    pub on_preview_image: Option<SelectionMenuAction>,
    pub on_reveal: Option<SelectionMenuAction>,
    pub on_add_reference: Option<SelectionMenuAction>,
    pub on_copy_primary: SelectionMenuAction,
    pub on_copy_relative: Option<SelectionMenuAction>,
    pub on_dismiss: SelectionMenuAction,
}

/// Renders the compact horizontal Onyx floating selection toolbar anchored above (or below)
/// the active transcript selection bounds.
pub fn render_selection_menu(
    anchor_bounds: Bounds<Pixels>,
    viewport_bounds: Bounds<Pixels>,
    detected: Option<&DetectedTarget>,
    callbacks: SelectionMenuCallbacks,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let panel_bg = if theme.is_dark() {
        theme.bg_popover
    } else {
        theme.bg_panel
    };

    let center_x = f32::from(anchor_bounds.left()) + f32::from(anchor_bounds.size.width) * 0.5;

    let clamped_x = center_x.clamp(
        f32::from(viewport_bounds.left()) + 96.0,
        (f32::from(viewport_bounds.right()) - 96.0).max(f32::from(viewport_bounds.left()) + 96.0),
    );

    let above_top =
        f32::from(anchor_bounds.top()) - SELECTION_MENU_EST_HEIGHT_PX - SELECTION_MENU_GAP_PX;

    let min_top = f32::from(viewport_bounds.top()) + 8.0;

    let (menu_top, anchor_corner, anim_offset_y) = if above_top >= min_top {
        (above_top, Anchor::TopLeft, px(4.0))
    } else {
        let below_top = f32::from(anchor_bounds.bottom()) + SELECTION_MENU_GAP_PX;

        (below_top, Anchor::TopLeft, px(-4.0))
    };

    let has_send_to_terminal = callbacks.on_send_to_terminal.is_some();
    let has_contextual = detected.is_some();

    let mut toolbar = div()
        .id("transcript-selection-menu-bar")
        .debug_selector(|| "transcript-selection-menu".to_string())
        .occlude()
        .flex()
        .items_center()
        .gap(px(2.0))
        .p(px(4.0))
        .rounded(px(11.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(panel_bg)
        .shadow(theme.shadow_card.clone())
        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .on_mouse_up(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .child(selection_toolbar_button(
            "selection-menu-copy",
            IconName::Copy,
            theme.fg_muted,
            tr!(cx, "chat.copy"),
            callbacks.on_copy,
            cx,
        ))
        .child(selection_toolbar_button(
            "selection-menu-quote",
            IconName::Quote,
            theme.fg_muted,
            tr!(cx, "chat.quote"),
            callbacks.on_quote,
            cx,
        ));

    if let Some(on_send_to_terminal) = callbacks.on_send_to_terminal {
        toolbar = toolbar.child(selection_toolbar_button(
            "selection-menu-send-to-terminal",
            IconName::Terminal,
            theme.accent,
            tr!(cx, "chat.send_to_terminal"),
            on_send_to_terminal,
            cx,
        ));
    }

    if has_contextual {
        toolbar = toolbar.child(
            div()
                .w(px(1.0))
                .h(px(16.0))
                .mx(px(2.0))
                .bg(theme.border_subtle),
        );
    }

    match detected {
        Some(DetectedTarget::LocalFile { .. }) => {
            if let Some(on_open_file) = callbacks.on_open_file {
                toolbar = toolbar.child(selection_toolbar_button(
                    "selection-menu-open-file",
                    IconName::FileCode,
                    theme.accent,
                    tr!(cx, "chat.open_file"),
                    on_open_file,
                    cx,
                ));
            }

            if let Some(on_add_ref) = callbacks.on_add_reference {
                toolbar = toolbar.child(selection_toolbar_button(
                    "selection-menu-add-ref",
                    IconName::AtSign,
                    theme.fg_muted,
                    tr!(cx, "chat.add_reference"),
                    on_add_ref,
                    cx,
                ));
            }
        }
        Some(DetectedTarget::ExternalUrl { is_mailto, .. }) => {
            if let Some(on_open_url) = callbacks.on_open_url {
                let (icon, label) = if *is_mailto {
                    (IconName::Mail, tr!(cx, "chat.open_mail"))
                } else {
                    (IconName::ExternalLink, tr!(cx, "chat.open_link"))
                };

                toolbar = toolbar.child(selection_toolbar_button(
                    "selection-menu-open-link",
                    icon,
                    theme.accent,
                    label,
                    on_open_url,
                    cx,
                ));
            }
        }
        None => {}
    }

    let est_width = if has_contextual && has_send_to_terminal {
        380.0
    } else if has_contextual || has_send_to_terminal {
        280.0
    } else {
        148.0
    };

    let left_x = (clamped_x - est_width * 0.5).max(f32::from(viewport_bounds.left()) + 8.0);

    let animated = overlay_surface_transition(
        ElementId::Name(SharedString::from("transcript-selection-menu-motion")),
        true,
        OverlayMotion::popover(point(0.5, 1.0), anim_offset_y),
        toolbar,
    );

    deferred(
        anchored()
            .position(point(px(left_x), px(menu_top)))
            .anchor(anchor_corner)
            .snap_to_window_with_margin(px(8.0))
            .child(animated),
    )
    .with_priority(OVERLAY_PRIORITY_POPOVER)
    .into_any_element()
}

fn selection_toolbar_button(
    id: &'static str,
    icon: IconName,
    icon_color: Hsla,
    label: SharedString,
    on_click: SelectionMenuAction,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control;
    let hover_fg = theme.fg_primary;

    div()
        .id(id)
        .debug_selector(move || id.to_string())
        .flex()
        .items_center()
        .gap(px(5.0))
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(7.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .text_color(theme.fg_secondary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .on_click(move |_event: &ClickEvent, window, cx| {
            cx.stop_propagation();

            on_click(window, cx);
        })
        .child(Icon::new(icon).size(px(13.0)).color(icon_color))
        .child(label)
        .into_any_element()
}

/// Renders the vertical right-click `ContextMenu` anchored at the pointer for an active
/// transcript selection, mirroring the contextual actions from `SelectionMenu`.
pub fn render_selection_context_menu(
    position: Point<Pixels>,
    transition_key: u64,
    detected: Option<&DetectedTarget>,
    callbacks: SelectionMenuCallbacks,
    on_dismiss: SelectionMenuAction,
    cx: &App,
) -> AnyElement {
    let on_copy = callbacks.on_copy;
    let on_quote = callbacks.on_quote;

    let mut items = vec![
        ContextMenuItem::action(tr!(cx, "chat.copy"), move |window, cx| {
            on_copy(window, cx);
        })
        .with_icon(IconName::Copy)
        .with_shortcut(primary_shortcut_label("C"))
        .with_debug_selector("selection-context-copy"),
        ContextMenuItem::action(tr!(cx, "chat.quote"), move |window, cx| {
            on_quote(window, cx);
        })
        .with_icon(IconName::Quote)
        .with_debug_selector("selection-context-quote"),
    ];

    if let Some(on_send_to_terminal) = callbacks.on_send_to_terminal {
        items.push(
            ContextMenuItem::action(tr!(cx, "chat.send_to_terminal"), move |window, cx| {
                on_send_to_terminal(window, cx);
            })
            .with_icon(IconName::Terminal)
            .with_debug_selector("selection-context-send-to-terminal"),
        );
    }

    match detected {
        Some(DetectedTarget::LocalFile { .. }) => {
            if callbacks.on_open_file.is_some() || callbacks.on_add_reference.is_some() {
                items.push(ContextMenuItem::Separator);
            }

            if let Some(on_open_file) = callbacks.on_open_file {
                items.push(
                    ContextMenuItem::action(tr!(cx, "chat.open_file"), move |window, cx| {
                        on_open_file(window, cx);
                    })
                    .with_icon(IconName::FileCode)
                    .with_debug_selector("selection-context-open-file"),
                );
            }

            if let Some(on_add_ref) = callbacks.on_add_reference {
                items.push(
                    ContextMenuItem::action(tr!(cx, "chat.add_reference"), move |window, cx| {
                        on_add_ref(window, cx);
                    })
                    .with_icon(IconName::AtSign)
                    .with_debug_selector("selection-context-add-ref"),
                );
            }
        }
        Some(DetectedTarget::ExternalUrl { is_mailto, .. }) => {
            if let Some(on_open_url) = callbacks.on_open_url {
                items.push(ContextMenuItem::Separator);

                let (icon, label) = if *is_mailto {
                    (IconName::Mail, tr!(cx, "chat.open_mail"))
                } else {
                    (IconName::ExternalLink, tr!(cx, "chat.open_link"))
                };

                items.push(
                    ContextMenuItem::action(label, move |window, cx| {
                        on_open_url(window, cx);
                    })
                    .with_icon(icon)
                    .with_debug_selector("selection-context-open-link"),
                );
            }
        }
        None => {}
    }

    ContextMenu::new("transcript-selection-context-menu", position, items)
        .min_width(px(188.0))
        .transition_key(transition_key)
        .on_dismiss(move |window, cx| {
            on_dismiss(window, cx);
        })
        .into_any_element()
}

/// Renders the compact vertical `LinkMenu` popover anchored below/above a clicked Markdown link.
pub fn render_link_menu(
    state: &LinkMenuState,
    viewport_bounds: Bounds<Pixels>,
    callbacks: LinkMenuCallbacks,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let panel_bg = if theme.is_dark() {
        theme.bg_popover
    } else {
        theme.bg_panel
    };

    let hover_bg = theme.bg_control;
    let hover_fg = theme.fg_primary;

    let (header_text, is_local, is_mailto) = match &state.target {
        DetectedTarget::LocalFile { display_path, .. } => (display_path.clone(), true, false),
        DetectedTarget::ExternalUrl { url, is_mailto } => (url.clone(), false, *is_mailto),
    };

    let shortcut_hint = if cfg!(target_os = "macos") {
        "⌘+Click"
    } else {
        "Ctrl+Click"
    };

    let copy_header = Rc::clone(&callbacks.on_copy_primary);

    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(header_text),
        )
        .child(
            div()
                .id("link-menu-header-copy")
                .debug_selector(|| "link-menu-header-copy".to_string())
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    copy_header(window, cx);
                })
                .child(
                    Icon::new(IconName::Copy)
                        .size(px(12.5))
                        .color(theme.fg_muted),
                ),
        );

    let mut body = div().flex().flex_col().gap(px(1.0)).p(px(4.0));

    if is_local {
        body = body.child(link_menu_item(
            "link-menu-open-file",
            IconName::FileCode,
            tr!(cx, "chat.open_file"),
            Some(SharedString::from(shortcut_hint)),
            callbacks.on_open_default,
            cx,
        ));

        if let Some(on_preview_image) = callbacks.on_preview_image {
            body = body.child(link_menu_item(
                "link-menu-preview-image",
                IconName::Image,
                tr!(cx, "chat.preview_image"),
                None,
                on_preview_image,
                cx,
            ));
        }

        if let Some(on_reveal) = callbacks.on_reveal {
            body = body.child(link_menu_item(
                "link-menu-reveal",
                IconName::FolderOpen,
                tr!(cx, "chat.reveal_file"),
                None,
                on_reveal,
                cx,
            ));
        }

        if let Some(on_add_ref) = callbacks.on_add_reference {
            body = body
                .child(div().h(px(1.0)).my(px(3.0)).bg(theme.border_subtle))
                .child(link_menu_item(
                    "link-menu-add-ref",
                    IconName::AtSign,
                    tr!(cx, "chat.add_reference"),
                    None,
                    on_add_ref,
                    cx,
                ));
        }

        body = body
            .child(div().h(px(1.0)).my(px(3.0)).bg(theme.border_subtle))
            .child(link_menu_item(
                "link-menu-copy-path",
                IconName::Copy,
                tr!(cx, "chat.copy_path"),
                None,
                callbacks.on_copy_primary,
                cx,
            ));

        if let Some(on_copy_rel) = callbacks.on_copy_relative {
            body = body.child(link_menu_item(
                "link-menu-copy-relative",
                IconName::FileText,
                tr!(cx, "chat.copy_relative_path"),
                None,
                on_copy_rel,
                cx,
            ));
        }
    } else {
        let (icon, open_label) = if is_mailto {
            (IconName::Mail, tr!(cx, "chat.open_in_mail"))
        } else {
            (IconName::ExternalLink, tr!(cx, "chat.open_in_browser"))
        };

        body = body
            .child(link_menu_item(
                "link-menu-open-external",
                icon,
                open_label,
                Some(SharedString::from(shortcut_hint)),
                callbacks.on_open_default,
                cx,
            ))
            .child(div().h(px(1.0)).my(px(3.0)).bg(theme.border_subtle))
            .child(link_menu_item(
                "link-menu-copy-url",
                IconName::Copy,
                tr!(cx, "chat.copy_url"),
                None,
                callbacks.on_copy_primary,
                cx,
            ));
    }

    let on_dismiss = callbacks.on_dismiss;

    let menu = div()
        .id("transcript-link-menu-card")
        .debug_selector(|| "transcript-link-menu".to_string())
        .occlude()
        .flex()
        .flex_col()
        .w(px(LINK_MENU_WIDTH_PX))
        .rounded(px(12.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(panel_bg)
        .shadow(theme.shadow_card.clone())
        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down_out(move |_event, window, cx| {
            on_dismiss(window, cx);
        })
        .child(header)
        .child(body);

    let est_height = if is_local { 248.0 } else { 132.0 };

    let has_viewport = f32::from(viewport_bounds.size.height) > 0.0;

    let fits_below = !has_viewport
        || f32::from(state.anchor_bounds.bottom()) + 6.0 + est_height + 8.0
            <= f32::from(viewport_bounds.bottom());

    let space_above =
        f32::from(state.anchor_bounds.top()) - 6.0 - f32::from(viewport_bounds.top()) - 8.0;

    let (anchor_pos, anchor_corner, anim_offset_y) = if !fits_below && space_above >= 120.0 {
        (
            point(
                state.anchor_bounds.left(),
                state.anchor_bounds.top() - px(6.0),
            ),
            Anchor::BottomLeft,
            px(4.0),
        )
    } else {
        (
            point(
                state.anchor_bounds.left(),
                state.anchor_bounds.bottom() + px(6.0),
            ),
            Anchor::TopLeft,
            px(-4.0),
        )
    };

    let animated = overlay_surface_transition(
        ElementId::Name(SharedString::from("transcript-link-menu-motion")),
        true,
        OverlayMotion::popover(point(0.0, 0.0), anim_offset_y),
        menu,
    );

    deferred(
        anchored()
            .position(anchor_pos)
            .anchor(anchor_corner)
            .snap_to_window_with_margin(px(8.0))
            .child(animated),
    )
    .with_priority(OVERLAY_PRIORITY_POPOVER)
    .into_any_element()
}

fn link_menu_item(
    id: &'static str,
    icon: IconName,
    label: SharedString,
    shortcut: Option<SharedString>,
    on_click: SelectionMenuAction,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control;

    let mut row = div()
        .id(id)
        .debug_selector(move || id.to_string())
        .flex()
        .items_center()
        .gap(px(8.0))
        .w_full()
        .h(px(30.0))
        .px(px(8.0))
        .rounded(px(7.0))
        .text_size(px(12.5))
        .text_color(theme.fg_primary)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
            cx.stop_propagation();
        })
        .on_click(move |_event: &ClickEvent, window, cx| {
            cx.stop_propagation();

            on_click(window, cx);
        })
        .child(Icon::new(icon).size(px(13.5)).color(theme.fg_muted))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(label),
        );

    if let Some(hint) = shortcut {
        row = row.child(
            div()
                .px(px(5.0))
                .py(px(1.0))
                .rounded(px(4.0))
                .bg(theme.bg_frame)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(px(10.5))
                .text_color(theme.fg_muted)
                .child(hint),
        );
    }

    row.into_any_element()
}
