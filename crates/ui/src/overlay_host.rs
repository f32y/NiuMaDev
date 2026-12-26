use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, Bounds, Context, CursorStyle, Div, ElementId, Entity, EntityId,
    FontWeight, Global, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, Pixels, Point, RenderOnce, SharedString, Stateful, Styled, Window, anchored,
    deferred, div, point, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::overlay_transition::{AnimatedPresence, OverlayMotion, overlay_surface_transition};
use crate::select::SelectAlign;
use crate::styled_ext::{StyledExt, h_between, h_stack, v_flex};
use crate::theme::Theme;

pub const OVERLAY_PRIORITY_SHEET: usize = 10;
pub const OVERLAY_PRIORITY_SELECT: usize = 20;
pub const OVERLAY_PRIORITY_POPOVER: usize = 30;
pub const OVERLAY_PRIORITY_CONTEXT_MENU: usize = 40;
pub const OVERLAY_PRIORITY_DIALOG: usize = 50;
pub const OVERLAY_PRIORITY_DIALOG_SELECT: usize = 55;
pub const OVERLAY_PRIORITY_SUBMODAL: usize = 60;
pub const OVERLAY_PRIORITY_SUBMODAL_SELECT: usize = 65;
pub const OVERLAY_PRIORITY_LIGHTBOX: usize = 70;
pub const OVERLAY_PRIORITY_CONFIRM: usize = 80;
pub const OVERLAY_PRIORITY_FLOATING_BANNER: usize = 85;
pub const OVERLAY_PRIORITY_TOAST: usize = 90;

macro_rules! define_setters {
    (@val $($name:ident($ty:ty) => $field:ident;)*) => {
        $(pub fn $name(mut self, value: $ty) -> Self { self.$field = value; self })*
    };
    (@opt $($name:ident($ty:ty) => $field:ident;)*) => {
        $(pub fn $name(mut self, value: $ty) -> Self { self.$field = Some(value); self })*
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OverlayLayer {
    Sheet,
    Select,
    Popover,
    ContextMenu,
    Dialog,
    DialogSelect,
    Submodal,
    SubmodalSelect,
    Lightbox,
    Confirm,
    FloatingBanner,
    Toast,
}

impl OverlayLayer {
    pub const fn priority(self) -> usize {
        match self {
            Self::Sheet => OVERLAY_PRIORITY_SHEET,
            Self::Select => OVERLAY_PRIORITY_SELECT,
            Self::Popover => OVERLAY_PRIORITY_POPOVER,
            Self::ContextMenu => OVERLAY_PRIORITY_CONTEXT_MENU,
            Self::Dialog => OVERLAY_PRIORITY_DIALOG,
            Self::DialogSelect => OVERLAY_PRIORITY_DIALOG_SELECT,
            Self::Submodal => OVERLAY_PRIORITY_SUBMODAL,
            Self::SubmodalSelect => OVERLAY_PRIORITY_SUBMODAL_SELECT,
            Self::Lightbox => OVERLAY_PRIORITY_LIGHTBOX,
            Self::Confirm => OVERLAY_PRIORITY_CONFIRM,
            Self::FloatingBanner => OVERLAY_PRIORITY_FLOATING_BANNER,
            Self::Toast => OVERLAY_PRIORITY_TOAST,
        }
    }
}

/// Root-level overlay container enforcing consistent stacking priorities across popovers,
/// context menus, modal dialogs, lightboxes, confirmations, and toasts.
#[derive(Default, IntoElement)]
pub struct OverlayHost {
    slots: Vec<(OverlayLayer, AnyElement, bool)>,
}

impl OverlayHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn mount(mut self, layer: OverlayLayer, element: impl IntoElement) -> Self {
        self.slots.push((layer, element.into_any_element(), false));
        self
    }

    pub fn mount_deferred(mut self, layer: OverlayLayer, element: impl IntoElement) -> Self {
        self.slots.push((layer, element.into_any_element(), true));
        self
    }
}

impl RenderOnce for OverlayHost {
    fn render(mut self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        if self.slots.is_empty() {
            return div().absolute().size_0().into_any_element();
        }

        self.slots.sort_by_key(|(layer, _, _)| *layer);

        // Full-window non-occluding container so deferred children lay out against the full window.
        let mut host = div().absolute().inset_0();

        for (layer, element, wrap) in self.slots {
            let child = if wrap {
                deferred(element)
                    .with_priority(layer.priority())
                    .into_any_element()
            } else {
                element
            };

            host = host.child(child);
        }

        host.into_any_element()
    }
}

pub type OverlayAction = Rc<dyn Fn(&mut Window, &mut App)>;

pub(crate) type EscapeAction = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransientOverlayKind {
    AutoSelect,
    FontSelect,
    PopoverMenu,
    HoverPopover,
    Dropdown,
    Completion,
    SelectionMenu,
}

struct ActiveOverlayEntry {
    kind: TransientOverlayKind,
    id: SharedString,
    entity_id: EntityId,
    is_open: Rc<dyn Fn(&App) -> bool>,
    dismiss: Rc<dyn Fn(&mut App) -> bool>,
}

/// Global coordinator ensuring at most one transient dropdown or popover stays open at once.
#[derive(Default)]
pub struct ActiveTransientOverlay {
    active: Option<ActiveOverlayEntry>,
}

impl Global for ActiveTransientOverlay {}

pub fn register_entity_overlay<T: 'static>(
    kind: TransientOverlayKind,
    id: SharedString,
    entity: &Entity<T>,
    is_open: impl Fn(&T) -> bool + 'static,
    close: impl Fn(&mut T, &mut Context<T>) + 'static,
    cx: &mut App,
) {
    let entity_id = entity.entity_id();
    let (w_open, w_close) = (entity.downgrade(), entity.downgrade());
    let is_open = Rc::new(is_open);
    let is_open_for_dismiss = Rc::clone(&is_open);

    let entry = ActiveOverlayEntry {
        kind,
        id,
        entity_id,
        is_open: Rc::new(move |cx| w_open.upgrade().is_some_and(|e| is_open(e.read(cx)))),
        dismiss: Rc::new(move |cx| {
            w_close.upgrade().is_some_and(|e| {
                e.update(cx, |this, cx| {
                    let was = is_open_for_dismiss(this);
                    close(this, cx);
                    was
                })
            })
        }),
    };

    let prev = cx
        .default_global::<ActiveTransientOverlay>()
        .active
        .replace(entry);

    if let Some(prev) = prev
        && prev.entity_id != entity_id
    {
        let _ = (prev.dismiss)(cx);
    }
}

pub fn unregister_transient_overlay(entity_id: EntityId, cx: &mut App) {
    if !cx.has_global::<ActiveTransientOverlay>() {
        return;
    }

    let slot = cx.default_global::<ActiveTransientOverlay>();

    if slot
        .active
        .as_ref()
        .is_some_and(|e| e.entity_id == entity_id)
    {
        slot.active = None;
    }
}

pub fn active_transient_overlay_kind(cx: &App) -> Option<TransientOverlayKind> {
    cx.try_global::<ActiveTransientOverlay>()
        .and_then(|slot| slot.active.as_ref())
        .filter(|entry| (entry.is_open)(cx))
        .map(|entry| entry.kind)
}

pub fn dismiss_other_transient_overlays(exclude_entity_id: EntityId, cx: &mut App) -> bool {
    let should_dismiss = cx
        .try_global::<ActiveTransientOverlay>()
        .and_then(|slot| slot.active.as_ref())
        .is_some_and(|entry| entry.entity_id != exclude_entity_id);

    should_dismiss
        && cx
            .default_global::<ActiveTransientOverlay>()
            .active
            .take()
            .is_some_and(|entry| (entry.dismiss)(cx))
}

pub fn dismiss_active_transient_overlay(cx: &mut App) -> bool {
    if !cx.has_global::<ActiveTransientOverlay>() {
        return false;
    }

    cx.default_global::<ActiveTransientOverlay>()
        .active
        .take()
        .is_some_and(|entry| (entry.dismiss)(cx))
}

pub(crate) fn open_presence_overlay<T: 'static>(
    kind: TransientOverlayKind,
    id: SharedString,
    state: &Entity<AnimatedPresence<T>>,
    value: T,
    cx: &mut App,
) {
    register_entity_overlay(
        kind,
        id,
        state,
        AnimatedPresence::is_open,
        AnimatedPresence::close_popover_self,
        cx,
    );

    state.update(cx, |p, cx| p.open(value, cx));
}

pub(crate) fn close_presence_overlay<T: 'static>(
    state: &Entity<AnimatedPresence<T>>,
    cx: &mut App,
) {
    unregister_transient_overlay(state.entity_id(), cx);
    state.update(cx, |p, cx| p.close_popover_self(cx));
}

pub(crate) fn active_overlay_matches(
    kind: TransientOverlayKind,
    id: Option<&str>,
    cx: &App,
) -> bool {
    cx.try_global::<ActiveTransientOverlay>()
        .and_then(|s| s.active.as_ref())
        .is_some_and(|e| {
            e.kind == kind && id.is_none_or(|id| e.id.as_ref() == id) && (e.is_open)(cx)
        })
}

pub(crate) fn dismiss_active_overlay(kind: TransientOverlayKind, cx: &mut App) -> bool {
    let matches = cx
        .try_global::<ActiveTransientOverlay>()
        .and_then(|s| s.active.as_ref())
        .is_some_and(|e| e.kind == kind);

    matches
        && cx
            .default_global::<ActiveTransientOverlay>()
            .active
            .take()
            .is_some_and(|e| (e.dismiss)(cx))
}

#[derive(Clone, Copy)]
pub enum OverlayPlacement {
    Point(Point<Pixels>),
    Attached {
        target: Bounds<Pixels>,
        corner: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
    },
    Relative {
        anchor: Anchor,
        offset: Point<Pixels>,
    },
}

pub fn popover_surface(theme: &Theme) -> Div {
    div()
        .surface(12.0, theme.border_strong, theme.bg_popover)
        .shadow(theme.shadow_popover.clone())
}

pub fn transient_popover_surface(
    theme: &Theme,
    open: bool,
    stop_right_click: bool,
    on_dismiss: Option<OverlayAction>,
) -> Div {
    popover_surface(theme).when(open, |s| {
        s.occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when(stop_right_click, |s| {
                s.on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            })
            .when_some(on_dismiss, |s, dismiss| {
                s.on_mouse_down_out(move |_, window, cx| dismiss(window, cx))
            })
    })
}

pub(crate) fn menu_popover_surface(
    theme: &Theme,
    open: bool,
    stop_right_click: bool,
    min_width: Pixels,
    on_dismiss: Option<OverlayAction>,
) -> Div {
    transient_popover_surface(theme, open, stop_right_click, on_dismiss)
        .flex()
        .flex_col()
        .gap(px(2.0))
        .min_w(min_width)
        .p(px(5.0))
}

pub(crate) fn dropdown_placement(align: SelectAlign, open_upward: bool) -> OverlayPlacement {
    let (anchor, y) = match (align, open_upward) {
        (SelectAlign::Left, false) => (Anchor::TopLeft, 6.0),
        (SelectAlign::Right, false) => (Anchor::TopRight, 6.0),
        (SelectAlign::Left, true) => (Anchor::BottomLeft, -34.0),
        (SelectAlign::Right, true) => (Anchor::BottomRight, -34.0),
    };

    OverlayPlacement::Relative {
        anchor,
        offset: point(px(0.0), px(y)),
    }
}

pub fn anchored_overlay(
    transition_id: impl Into<ElementId>,
    placement: OverlayPlacement,
    open: bool,
    priority: usize,
    viewport_margin: Pixels,
    surface: impl IntoElement,
) -> AnyElement {
    let (anchor, positioned) = match placement {
        OverlayPlacement::Point(pos) => (
            Anchor::TopLeft,
            anchored().position(pos).anchor(Anchor::TopLeft),
        ),
        OverlayPlacement::Attached {
            target,
            corner,
            anchor,
            offset,
        } => (
            anchor,
            anchored()
                .attach(target, corner)
                .anchor(anchor)
                .offset(offset),
        ),
        OverlayPlacement::Relative { anchor, offset } => {
            (anchor, anchored().anchor(anchor).offset(offset))
        }
    };

    let (px_x, px_y) = match anchor {
        Anchor::TopLeft => (0.0, 0.0),
        Anchor::TopCenter => (0.5, 0.0),
        Anchor::TopRight => (1.0, 0.0),
        Anchor::LeftCenter => (0.0, 0.5),
        Anchor::RightCenter => (1.0, 0.5),
        Anchor::BottomLeft => (0.0, 1.0),
        Anchor::BottomCenter => (0.5, 1.0),
        Anchor::BottomRight => (1.0, 1.0),
    };

    let offset_y = if px_y > 0.5 { 4.0 } else { -4.0 };

    let animated = overlay_surface_transition(
        transition_id,
        open,
        OverlayMotion::popover(point(px_x, px_y), px(offset_y)),
        surface,
    );

    let layer = deferred(
        positioned
            .snap_to_window_with_margin(viewport_margin)
            .child(animated),
    )
    .with_priority(priority);

    if matches!(placement, OverlayPlacement::Relative { .. }) {
        div().relative().size_0().child(layer).into_any_element()
    } else {
        layer.into_any_element()
    }
}

pub(crate) fn aligned_dropdown_root(align: SelectAlign) -> Div {
    match align {
        SelectAlign::Left => v_flex().items_start(),
        SelectAlign::Right => v_flex().items_end(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn dropdown_trigger_pill(
    id: SharedString,
    is_open: bool,
    disabled: bool,
    compact: bool,
    warn: bool,
    min_width: Pixels,
    max_width: Option<Pixels>,
    content: AnyElement,
    on_open: Option<OverlayAction>,
    theme: &Theme,
) -> Stateful<Div> {
    let (hover_bg, idle_bg, gap, h, pl, pr, text) = if compact {
        (
            theme.bg_control,
            Hsla::transparent_black(),
            5.0,
            28.0,
            9.0,
            9.0,
            12.0,
        )
    } else {
        (
            theme.bg_control_hover,
            theme.bg_control,
            10.0,
            32.0,
            14.0,
            11.0,
            13.0,
        )
    };

    let fg = match (disabled, warn, compact) {
        (true, _, _) => theme.fg_muted,
        (false, true, _) => theme.warn,
        (false, false, true) => theme.fg_secondary,
        (false, false, false) => theme.fg_primary,
    };

    let debug_id = id.clone();

    let base = h_between()
        .id(id)
        .debug_selector(move || debug_id.to_string())
        .rounded_full()
        .bg(if is_open { hover_bg } else { idle_bg })
        .text_color(fg)
        .flex_shrink_0()
        .gap(px(gap))
        .h(px(h))
        .pl(px(pl))
        .pr(px(pr))
        .text_size(px(text))
        .when(compact, |s| s.font_weight(FontWeight::MEDIUM))
        .when(!compact, |s| s.min_w(min_width))
        .when_some(max_width, |s, max_w| s.max_w(max_w))
        .child(content)
        .child(
            Icon::new(IconName::ChevronDown)
                .size(px(12.0))
                .color(theme.fg_muted),
        );

    if disabled {
        return base.opacity(0.48).cursor(CursorStyle::OperationNotAllowed);
    }

    base.cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .when_some((!is_open).then_some(on_open).flatten(), |s, open_cb| {
            s.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                open_cb(window, cx);
            })
        })
}

pub(crate) fn menu_option_row(
    id: impl Into<ElementId>,
    gap: Pixels,
    left: impl IntoElement,
    trailing: Option<Div>,
    bg_override: Option<Hsla>,
    hover_bg: Option<Hsla>,
) -> Stateful<Div> {
    let row = h_between()
        .id(id)
        .gap(gap)
        .w_full()
        .px(px(10.0))
        .rounded(px(8.0))
        .child(left)
        .when_some(trailing, |r, t| r.child(t));

    if let Some(bg) = bg_override {
        row.bg(bg)
    } else if let Some(hover) = hover_bg {
        row.hover(move |s| s.bg(hover))
    } else {
        row
    }
}

pub(crate) fn menu_section_header(title: SharedString, theme: &Theme) -> Div {
    div()
        .px(px(10.0))
        .text_size(px(11.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.fg_muted)
        .child(title)
}

pub(crate) fn menu_pill_badge(
    label: SharedString,
    bg: Hsla,
    text_size: Pixels,
    py: Pixels,
    theme: &Theme,
) -> Div {
    div()
        .px(px(6.0))
        .py(py)
        .rounded_full()
        .bg(bg)
        .text_size(text_size)
        .text_color(theme.fg_muted)
        .child(label)
}

pub(crate) fn menu_trailing_with_check(
    gap: f32,
    extra: Option<AnyElement>,
    check_color: Option<Hsla>,
) -> Div {
    h_stack(gap)
        .flex_shrink_0()
        .when_some(extra, |t, el| t.child(el))
        .when_some(check_color, |t, c| {
            t.child(Icon::new(IconName::Check).size(px(14.0)).color(c))
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuNavAction {
    Move(isize),
    First,
    Last,
    Confirm,
    Dismiss,
}

pub(crate) fn is_unmodified_enter(event: &KeyDownEvent) -> bool {
    let m = event.keystroke.modifiers;
    event.keystroke.key == "enter" && !m.shift && !m.control && !m.alt && !m.platform
}

pub fn parse_menu_nav_key(event: &KeyDownEvent) -> Option<MenuNavAction> {
    let m = event.keystroke.modifiers;

    if m.control || m.alt || m.platform {
        return None;
    }

    match event.keystroke.key.as_str() {
        "down" => Some(MenuNavAction::Move(1)),
        "up" => Some(MenuNavAction::Move(-1)),
        "home" => Some(MenuNavAction::First),
        "end" => Some(MenuNavAction::Last),
        "enter" if !m.shift => Some(MenuNavAction::Confirm),
        "escape" => Some(MenuNavAction::Dismiss),
        _ => None,
    }
}

pub fn step_selectable_index(
    len: usize,
    current: Option<usize>,
    delta: isize,
    is_selectable: impl Fn(usize) -> bool,
) -> Option<usize> {
    if len == 0 {
        return None;
    }

    let step = if delta >= 0 { 1isize } else { -1 };

    let mut cursor = match current {
        Some(cur) if cur < len => cur,
        _ if step > 0 => len - 1,
        _ => 0,
    };

    for _ in 0..delta.unsigned_abs().max(1) {
        cursor = (0..len).find_map(|_| {
            cursor = (cursor as isize + step).rem_euclid(len as isize) as usize;
            is_selectable(cursor).then_some(cursor)
        })?;
    }

    Some(cursor)
}

pub fn edge_selectable_index(
    len: usize,
    from_end: bool,
    is_selectable: impl Fn(usize) -> bool,
) -> Option<usize> {
    if from_end {
        (0..len).rev().find(|&i| is_selectable(i))
    } else {
        (0..len).find(|&i| is_selectable(i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_layers_have_strictly_increasing_non_colliding_priorities() {
        let layers = [
            OverlayLayer::Sheet,
            OverlayLayer::Select,
            OverlayLayer::Popover,
            OverlayLayer::ContextMenu,
            OverlayLayer::Dialog,
            OverlayLayer::DialogSelect,
            OverlayLayer::Submodal,
            OverlayLayer::SubmodalSelect,
            OverlayLayer::Lightbox,
            OverlayLayer::Confirm,
            OverlayLayer::FloatingBanner,
            OverlayLayer::Toast,
        ];

        for pair in layers.windows(2) {
            assert!(pair[0] < pair[1], "{:?} < {:?}", pair[0], pair[1]);
            assert!(
                pair[0].priority() < pair[1].priority(),
                "{:?} ({}) < {:?} ({})",
                pair[0],
                pair[0].priority(),
                pair[1],
                pair[1].priority()
            );
        }
    }
}
