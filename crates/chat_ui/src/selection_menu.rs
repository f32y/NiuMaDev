//! Floating `SelectionMenu` toolbar and `LinkMenu` popover for transcript selections and links.

use std::rc::Rc;

use gpui::{
    Anchor, AnyElement, App, Bounds, ElementId, IntoElement, ParentElement, Pixels, Point,
    SharedString, Styled, Window, point, px,
};
use nmd_i18n::{reveal_file_label, tr};
use nmd_ui::{
    ActiveTheme, ContextMenu, ContextMenuItem, CopyButton, FloatingActionBar, FloatingActionItem,
    IconName, OVERLAY_PRIORITY_POPOVER, OverlayPlacement, StyledExt, UiSize, h_between_gap,
    primary_shortcut_label, text_el,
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

/// Renders the compact horizontal Onyx floating selection toolbar anchored above (or below)
/// the active transcript selection bounds.
pub fn render_selection_menu(
    anchor_bounds: Bounds<Pixels>,
    viewport_bounds: Bounds<Pixels>,
    detected: Option<&DetectedTarget>,
    callbacks: SelectionMenuCallbacks,
    cx: &App,
) -> AnyElement {
    let center_x = f32::from(anchor_bounds.left()) + f32::from(anchor_bounds.size.width) * 0.5;
    let min_x = f32::from(viewport_bounds.left()) + 96.0;
    let clamped_x = center_x.clamp(
        min_x,
        (f32::from(viewport_bounds.right()) - 96.0).max(min_x),
    );
    let above_top =
        f32::from(anchor_bounds.top()) - SELECTION_MENU_EST_HEIGHT_PX - SELECTION_MENU_GAP_PX;

    let menu_top = if above_top >= f32::from(viewport_bounds.top()) + 8.0 {
        above_top
    } else {
        f32::from(anchor_bounds.bottom()) + SELECTION_MENU_GAP_PX
    };

    let has_ask_in_side = callbacks.on_ask_in_side.is_some();
    let has_send_to_terminal = callbacks.on_send_to_terminal.is_some();
    let has_contextual = detected.is_some();

    let items = build_selection_action_specs(detected, callbacks, cx)
        .into_iter()
        .map(|spec| match spec {
            SelectionActionSpec::Separator => FloatingActionItem::separator(),
            SelectionActionSpec::Action(a) => {
                let full_id = SharedString::from(format!("selection-menu-{}", a.id_suffix));
                let action = a.action;

                let mut item = FloatingActionItem::button(full_id.clone(), a.icon, a.label)
                    .debug_selector(full_id)
                    .on_click(move |_ev, window, cx| action(window, cx));

                if a.accent_icon {
                    item = item.accent_icon();
                }

                item
            }
        });

    let base_width = match (has_contextual, has_send_to_terminal) {
        (true, true) => 380.0,
        (true, false) | (false, true) => 280.0,
        (false, false) => 148.0,
    };

    let est_width = base_width + if has_ask_in_side { 96.0 } else { 0.0 };
    let left_x = (clamped_x - est_width * 0.5).max(f32::from(viewport_bounds.left()) + 8.0);

    FloatingActionBar::anchored(
        "transcript-selection-menu-bar",
        OverlayPlacement::Point(point(px(left_x), px(menu_top))),
    )
    .motion_id(ElementId::Name(SharedString::new_static(
        "transcript-selection-menu-motion",
    )))
    .debug_selector("transcript-selection-menu")
    .items(items)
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

    let header = h_between_gap(8.0)
        .pad_xy(10.0, 8.0)
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(text_el(11.5, theme.fg_muted, header_text).ellipsis())
        .child(
            CopyButton::icon("link-menu-header-copy")
                .size(UiSize::Xxs)
                .debug_selector(|| "link-menu-header-copy".to_string())
                .on_click(move |_event, window, cx| copy_header(window, cx)),
        );

    let mut items: Vec<ContextMenuItem> = Vec::with_capacity(8);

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
                let mut item = context_action(label, icon, id, action);

                if let Some(hint) = hint {
                    item = item.with_shortcut(hint);
                }

                items.push(item);
            }
        }

        if let Some(on_add_ref) = cb.on_add_reference {
            items.push(ContextMenuItem::Separator);

            items.push(context_action(
                tr!(cx, "chat.add_reference"),
                IconName::AtSign,
                "link-menu-add-ref",
                on_add_ref,
            ));
        }

        items.push(ContextMenuItem::Separator);

        items.push(context_action(
            tr!(cx, "chat.copy_path"),
            IconName::Copy,
            "link-menu-copy-path",
            cb.on_copy_primary,
        ));

        if let Some(on_copy_rel) = cb.on_copy_relative {
            items.push(context_action(
                tr!(cx, "chat.copy_relative_path"),
                IconName::FileText,
                "link-menu-copy-relative",
                on_copy_rel,
            ));
        }
    } else {
        let (icon, open_label) = if is_mailto {
            (IconName::Mail, tr!(cx, "chat.open_in_mail"))
        } else {
            (IconName::ExternalLink, tr!(cx, "chat.open_in_browser"))
        };

        items.push(
            context_action(
                open_label,
                icon,
                "link-menu-open-external",
                cb.on_open_default,
            )
            .with_shortcut(shortcut_hint),
        );

        items.push(ContextMenuItem::Separator);

        items.push(context_action(
            tr!(cx, "chat.copy_url"),
            IconName::Copy,
            "link-menu-copy-url",
            cb.on_copy_primary,
        ));
    }

    let est_height = if is_local { 248.0 } else { 132.0 };
    let fits_below = f32::from(viewport_bounds.size.height) <= 0.0
        || f32::from(state.anchor_bounds.bottom()) + 6.0 + est_height + 8.0
            <= f32::from(viewport_bounds.bottom());
    let space_above =
        f32::from(state.anchor_bounds.top()) - 6.0 - f32::from(viewport_bounds.top()) - 8.0;

    let (corner, anchor, offset) = if !fits_below && space_above >= 120.0 {
        (
            Anchor::TopLeft,
            Anchor::BottomLeft,
            point(px(0.0), px(-6.0)),
        )
    } else {
        (Anchor::BottomLeft, Anchor::TopLeft, point(px(0.0), px(6.0)))
    };

    let on_dismiss = cb.on_dismiss;

    ContextMenu::attached(
        "transcript-link-menu",
        state.anchor_bounds,
        corner,
        anchor,
        offset,
        items,
    )
    .header(header)
    .width(px(LINK_MENU_WIDTH_PX))
    .priority(OVERLAY_PRIORITY_POPOVER)
    .on_dismiss(move |window, cx| on_dismiss(window, cx))
    .into_any_element()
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
