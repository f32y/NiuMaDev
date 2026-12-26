//! Floating `SelectionMenu` toolbar and `LinkMenu` popover for transcript selections and links.

use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, Bounds, ClickEvent, Div, ElementId, FontWeight, Hsla,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Window, anchored, deferred, div, point, px,
};
use nmd_i18n::{reveal_file_label, tr};
use nmd_ui::{
    ActiveTheme, ContextMenu, ContextMenuItem, Icon, IconButton, IconName, Kbd,
    OVERLAY_PRIORITY_POPOVER, OverlayMotion, StyledExt, Theme, UiSize, h_between, h_stack,
    overlay_surface_transition, primary_shortcut_label, v_stack,
};

use crate::image_cache::ImageLightboxRequest;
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

/// State describing an open right-click context menu for a transcript image.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageContextMenuState {
    pub position: Point<Pixels>,
    pub gallery: ImageLightboxRequest,
    pub relative_path: Option<SharedString>,
}

/// Handlers invoked by the inline image right-click `ContextMenu`.
pub struct ImageContextMenuCallbacks {
    pub on_view_lightbox: SelectionMenuAction,
    pub on_copy_image: SelectionMenuAction,
    pub on_save_image: SelectionMenuAction,
    pub on_copy_path: Option<SelectionMenuAction>,
    pub on_copy_relative_path: Option<SelectionMenuAction>,
    pub on_open_file: Option<SelectionMenuAction>,
    pub on_reveal_file: Option<SelectionMenuAction>,
    pub on_copy_url: Option<SelectionMenuAction>,
    pub on_open_url: Option<SelectionMenuAction>,
    pub on_dismiss: SelectionMenuAction,
}

/// Handlers invoked by the floating `SelectionMenu` toolbar.
pub struct SelectionMenuCallbacks {
    pub on_copy: SelectionMenuAction,
    pub on_quote: SelectionMenuAction,
    pub on_ask_in_side: Option<SelectionMenuAction>,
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

fn popover_surface(
    id: &'static str,
    selector: &'static str,
    radius_px: f32,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || selector.to_string())
        .occlude()
        .rounded(px(radius_px))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.elevated_surface())
        .shadow(theme.shadow_card.clone())
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
}

fn render_floating_popover(
    motion_id: &'static str,
    origin: Point<f32>,
    anim_offset_y: Pixels,
    position: Point<Pixels>,
    anchor_corner: Anchor,
    content: impl IntoElement,
) -> AnyElement {
    let animated = overlay_surface_transition(
        ElementId::Name(SharedString::new_static(motion_id)),
        true,
        OverlayMotion::popover(origin, anim_offset_y),
        content,
    );

    deferred(
        anchored()
            .position(position)
            .anchor(anchor_corner)
            .snap_to_window_with_margin(px(8.0))
            .child(animated),
    )
    .with_priority(OVERLAY_PRIORITY_POPOVER)
    .into_any_element()
}

fn attach_menu_click(el: Stateful<Div>, on_click: SelectionMenuAction) -> Stateful<Div> {
    el.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_event: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_click(window, cx);
        })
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
    let center_x = f32::from(anchor_bounds.left()) + f32::from(anchor_bounds.size.width) * 0.5;
    let min_x = f32::from(viewport_bounds.left()) + 96.0;
    let clamped_x = center_x.clamp(
        min_x,
        (f32::from(viewport_bounds.right()) - 96.0).max(min_x),
    );
    let above_top =
        f32::from(anchor_bounds.top()) - SELECTION_MENU_EST_HEIGHT_PX - SELECTION_MENU_GAP_PX;

    let (menu_top, anim_offset_y) = if above_top >= f32::from(viewport_bounds.top()) + 8.0 {
        (above_top, px(4.0))
    } else {
        (
            f32::from(anchor_bounds.bottom()) + SELECTION_MENU_GAP_PX,
            px(-4.0),
        )
    };

    let has_ask_in_side = callbacks.on_ask_in_side.is_some();
    let has_send_to_terminal = callbacks.on_send_to_terminal.is_some();
    let has_contextual = detected.is_some();

    let mut toolbar = popover_surface(
        "transcript-selection-menu-bar",
        "transcript-selection-menu",
        11.0,
        theme,
    )
    .flex()
    .items_center()
    .gap(px(2.0))
    .p(px(4.0))
    .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    for spec in build_selection_action_specs(detected, callbacks, cx) {
        toolbar = match spec {
            SelectionActionSpec::Separator => toolbar.child(
                div()
                    .w(px(1.0))
                    .h(px(16.0))
                    .mx(px(2.0))
                    .bg(theme.border_subtle),
            ),
            SelectionActionSpec::Action(a) => {
                let icon_color = if a.accent_icon {
                    theme.accent
                } else {
                    theme.fg_muted
                };

                toolbar.child(selection_toolbar_button(
                    a.id_suffix,
                    a.icon,
                    icon_color,
                    a.label,
                    a.action,
                    theme,
                ))
            }
        };
    }

    let base_width = match (has_contextual, has_send_to_terminal) {
        (true, true) => 380.0,
        (true, false) | (false, true) => 280.0,
        (false, false) => 148.0,
    };

    let est_width = base_width + if has_ask_in_side { 96.0 } else { 0.0 };
    let left_x = (clamped_x - est_width * 0.5).max(f32::from(viewport_bounds.left()) + 8.0);

    render_floating_popover(
        "transcript-selection-menu-motion",
        point(0.5, 1.0),
        anim_offset_y,
        point(px(left_x), px(menu_top)),
        Anchor::TopLeft,
        toolbar,
    )
}

fn selection_toolbar_button(
    id_suffix: &'static str,
    icon: IconName,
    icon_color: Hsla,
    label: SharedString,
    on_click: SelectionMenuAction,
    theme: &Theme,
) -> AnyElement {
    let hover_bg = theme.bg_control;
    let hover_fg = theme.fg_primary;
    let full_id = SharedString::from(format!("selection-menu-{id_suffix}"));
    let debug_id = full_id.clone();

    attach_menu_click(
        h_stack(5.0)
            .id(full_id)
            .debug_selector(move || debug_id.to_string())
            .h(px(28.0))
            .px(px(8.0))
            .rounded(px(7.0))
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .whitespace_nowrap()
            .text_color(theme.fg_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
            .child(Icon::new(icon).size(px(13.0)).color(icon_color))
            .child(label),
        on_click,
    )
    .into_any_element()
}

fn context_action(
    label: SharedString,
    icon: IconName,
    selector: impl Into<SharedString>,
    action: SelectionMenuAction,
) -> ContextMenuItem {
    ContextMenuItem::action(label, move |window, cx| action(window, cx))
        .with_icon(icon)
        .with_debug_selector(selector)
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
    let items: Vec<ContextMenuItem> = build_selection_action_specs(detected, callbacks, cx)
        .into_iter()
        .map(|spec| match spec {
            SelectionActionSpec::Separator => ContextMenuItem::Separator,
            SelectionActionSpec::Action(a) => {
                let mut item = context_action(
                    a.label,
                    a.icon,
                    format!("selection-context-{}", a.id_suffix),
                    a.action,
                );

                if let Some(shortcut) = a.shortcut {
                    item = item.with_shortcut(shortcut);
                }

                item
            }
        })
        .collect();

    ContextMenu::new("transcript-selection-context-menu", position, items)
        .min_width(px(188.0))
        .transition_key(transition_key)
        .on_dismiss(move |window, cx| on_dismiss(window, cx))
        .into_any_element()
}

fn push_optional_context_group(
    items: &mut Vec<ContextMenuItem>,
    group: impl IntoIterator<Item = Option<ContextMenuItem>>,
) {
    let start_len = items.len();

    for item in group.into_iter().flatten() {
        if items.len() == start_len {
            items.push(ContextMenuItem::Separator);
        }
        items.push(item);
    }
}

/// Renders the vertical right-click `ContextMenu` anchored at the pointer for an inline,
/// user-attachment, or work-group image.
pub fn render_image_context_menu(
    position: Point<Pixels>,
    transition_key: u64,
    cb: ImageContextMenuCallbacks,
    cx: &App,
) -> AnyElement {
    let opt = |action: Option<SelectionMenuAction>, label, icon, sel: &'static str| {
        action.map(|a| context_action(label, icon, sel, a))
    };

    let mut items = vec![
        context_action(
            tr!(cx, "lightbox.view_image"),
            IconName::Eye,
            "image-context-view",
            cb.on_view_lightbox,
        ),
        context_action(
            tr!(cx, "lightbox.copy_image"),
            IconName::Copy,
            "image-context-copy",
            cb.on_copy_image,
        ),
        context_action(
            tr!(cx, "lightbox.save_image"),
            IconName::Download,
            "image-context-save",
            cb.on_save_image,
        ),
    ];

    push_optional_context_group(
        &mut items,
        [
            opt(
                cb.on_copy_path,
                tr!(cx, "chat.copy_path"),
                IconName::Copy,
                "image-context-copy-path",
            ),
            opt(
                cb.on_copy_relative_path,
                tr!(cx, "chat.copy_relative_path"),
                IconName::Copy,
                "image-context-copy-relative-path",
            ),
            opt(
                cb.on_open_file,
                tr!(cx, "lightbox.open_file"),
                IconName::ExternalLink,
                "image-context-open-file",
            ),
            opt(
                cb.on_reveal_file,
                reveal_file_label(cx),
                IconName::FolderOpen,
                "image-context-reveal-file",
            ),
        ],
    );

    push_optional_context_group(
        &mut items,
        [
            opt(
                cb.on_copy_url,
                tr!(cx, "chat.copy_url"),
                IconName::Copy,
                "image-context-copy-url",
            ),
            opt(
                cb.on_open_url,
                tr!(cx, "lightbox.open_external"),
                IconName::ExternalLink,
                "image-context-open-url",
            ),
        ],
    );

    let on_dismiss = cb.on_dismiss;

    ContextMenu::new("transcript-image-context-menu", position, items)
        .min_width(px(196.0))
        .transition_key(transition_key)
        .on_dismiss(move |window, cx| on_dismiss(window, cx))
        .into_any_element()
}

/// Renders the compact vertical `LinkMenu` popover anchored below/above a clicked Markdown link.
pub fn render_link_menu(
    state: &LinkMenuState,
    viewport_bounds: Bounds<Pixels>,
    cb: LinkMenuCallbacks,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();

    let (header_text, is_local, is_mailto) = match &state.target {
        DetectedTarget::LocalFile { display_path, .. } => (display_path.clone(), true, false),
        DetectedTarget::ExternalUrl { url, is_mailto } => (url.clone(), false, *is_mailto),
    };

    let shortcut_hint = primary_shortcut_label("Click", cx.platform_info().os);
    let copy_header = Rc::clone(&cb.on_copy_primary);

    let header = h_between()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .ellipsis()
                .text_size(px(11.5))
                .text_color(theme.fg_muted)
                .child(header_text),
        )
        .child(
            IconButton::new("link-menu-header-copy", IconName::Copy)
                .size(UiSize::Xxs)
                .ghost()
                .icon_color(theme.fg_muted)
                .debug_selector(|| "link-menu-header-copy".to_string())
                .stop_propagation()
                .on_click(move |_event, window, cx| copy_header(window, cx)),
        );

    let divider = || {
        div()
            .h(px(1.0))
            .my(px(3.0))
            .bg(theme.border_subtle)
            .into_any_element()
    };

    let mut entries: Vec<AnyElement> = Vec::with_capacity(8);

    if is_local {
        for (id, icon, label, hint, action) in [
            (
                "link-menu-open-file",
                IconName::FileCode,
                tr!(cx, "chat.open_file"),
                Some(shortcut_hint),
                Some(cb.on_open_default),
            ),
            (
                "link-menu-preview-image",
                IconName::Image,
                tr!(cx, "chat.preview_image"),
                None,
                cb.on_preview_image,
            ),
            (
                "link-menu-reveal",
                IconName::FolderOpen,
                reveal_file_label(cx),
                None,
                cb.on_reveal,
            ),
        ] {
            if let Some(action) = action {
                entries.push(link_menu_item(id, icon, label, hint, action, theme));
            }
        }

        if let Some(on_add_ref) = cb.on_add_reference {
            entries.push(divider());

            entries.push(link_menu_item(
                "link-menu-add-ref",
                IconName::AtSign,
                tr!(cx, "chat.add_reference"),
                None,
                on_add_ref,
                theme,
            ));
        }

        entries.push(divider());

        entries.push(link_menu_item(
            "link-menu-copy-path",
            IconName::Copy,
            tr!(cx, "chat.copy_path"),
            None,
            cb.on_copy_primary,
            theme,
        ));

        if let Some(on_copy_rel) = cb.on_copy_relative {
            entries.push(link_menu_item(
                "link-menu-copy-relative",
                IconName::FileText,
                tr!(cx, "chat.copy_relative_path"),
                None,
                on_copy_rel,
                theme,
            ));
        }
    } else {
        let (icon, open_label) = if is_mailto {
            (IconName::Mail, tr!(cx, "chat.open_in_mail"))
        } else {
            (IconName::ExternalLink, tr!(cx, "chat.open_in_browser"))
        };

        entries.push(link_menu_item(
            "link-menu-open-external",
            icon,
            open_label,
            Some(shortcut_hint),
            cb.on_open_default,
            theme,
        ));

        entries.push(divider());

        entries.push(link_menu_item(
            "link-menu-copy-url",
            IconName::Copy,
            tr!(cx, "chat.copy_url"),
            None,
            cb.on_copy_primary,
            theme,
        ));
    }

    let body = v_stack(1.0).p(px(4.0)).children(entries);
    let on_dismiss = cb.on_dismiss;

    let menu = popover_surface(
        "transcript-link-menu-card",
        "transcript-link-menu",
        12.0,
        theme,
    )
    .flex()
    .flex_col()
    .w(px(LINK_MENU_WIDTH_PX))
    .on_mouse_down_out(move |_event, window, cx| on_dismiss(window, cx))
    .child(header)
    .child(body);

    let est_height = if is_local { 248.0 } else { 132.0 };
    let fits_below = f32::from(viewport_bounds.size.height) <= 0.0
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

    render_floating_popover(
        "transcript-link-menu-motion",
        point(0.0, 0.0),
        anim_offset_y,
        anchor_pos,
        anchor_corner,
        menu,
    )
}

fn link_menu_item(
    id: &'static str,
    icon: IconName,
    label: SharedString,
    shortcut: Option<SharedString>,
    on_click: SelectionMenuAction,
    theme: &Theme,
) -> AnyElement {
    let hover_bg = theme.bg_control;

    let mut row = attach_menu_click(
        h_stack(8.0)
            .id(id)
            .debug_selector(move || id.to_string())
            .w_full()
            .h(px(30.0))
            .px(px(8.0))
            .rounded(px(7.0))
            .text_size(px(12.5))
            .text_color(theme.fg_primary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(Icon::new(icon).size(px(13.5)).color(theme.fg_muted))
            .child(div().ellipsis().child(label)),
        on_click,
    );

    if let Some(hint) = shortcut {
        row = row.child(Kbd::new(hint));
    }

    row.into_any_element()
}

struct SelectionAction {
    id_suffix: &'static str,
    icon: IconName,
    accent_icon: bool,
    label: SharedString,
    shortcut: Option<SharedString>,
    action: SelectionMenuAction,
}

enum SelectionActionSpec {
    Separator,
    Action(SelectionAction),
}

fn build_selection_action_specs(
    detected: Option<&DetectedTarget>,
    cb: SelectionMenuCallbacks,
    cx: &App,
) -> Vec<SelectionActionSpec> {
    let item = |id_suffix, icon, accent_icon, label, shortcut, action| {
        SelectionActionSpec::Action(SelectionAction {
            id_suffix,
            icon,
            accent_icon,
            label,
            shortcut,
            action,
        })
    };

    let mut specs = vec![
        item(
            "copy",
            IconName::Copy,
            false,
            tr!(cx, "chat.copy"),
            Some(primary_shortcut_label("C", cx.platform_info().os)),
            cb.on_copy,
        ),
        item(
            "quote",
            IconName::Quote,
            false,
            tr!(cx, "chat.quote"),
            None,
            cb.on_quote,
        ),
    ];

    for (suffix, icon, accent, label, action) in [
        (
            "ask-in-side",
            IconName::PanelRight,
            false,
            tr!(cx, "chat.ask_in_side"),
            cb.on_ask_in_side,
        ),
        (
            "send-to-terminal",
            IconName::Terminal,
            true,
            tr!(cx, "chat.send_to_terminal"),
            cb.on_send_to_terminal,
        ),
    ] {
        if let Some(action) = action {
            specs.push(item(suffix, icon, accent, label, None, action));
        }
    }

    match detected {
        Some(DetectedTarget::LocalFile { .. }) => {
            if cb.on_open_file.is_some() || cb.on_add_reference.is_some() {
                specs.push(SelectionActionSpec::Separator);
            }

            if let Some(action) = cb.on_open_file {
                specs.push(item(
                    "open-file",
                    IconName::FileCode,
                    true,
                    tr!(cx, "chat.open_file"),
                    None,
                    action,
                ));
            }

            if let Some(action) = cb.on_add_reference {
                specs.push(item(
                    "add-ref",
                    IconName::AtSign,
                    false,
                    tr!(cx, "chat.add_reference"),
                    None,
                    action,
                ));
            }
        }
        Some(DetectedTarget::ExternalUrl { is_mailto, .. }) => {
            if let Some(action) = cb.on_open_url {
                specs.push(SelectionActionSpec::Separator);

                let (icon, label) = if *is_mailto {
                    (IconName::Mail, tr!(cx, "chat.open_mail"))
                } else {
                    (IconName::ExternalLink, tr!(cx, "chat.open_link"))
                };

                specs.push(item("open-link", icon, true, label, None, action));
            }
        }
        None => {}
    }

    specs
}
