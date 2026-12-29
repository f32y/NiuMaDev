//! Shared hover-triggered popover controller and surface chrome for isolated leaf triggers.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, Bounds, ClickEvent, Context, Div, ElementId, FontWeight,
    InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point, RenderOnce,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Task, Window, canvas, div, point,
    px,
};

use crate::assets::IconName;
use crate::icon::{Icon, Spinner};
use crate::overlay_host::{
    OVERLAY_PRIORITY_POPOVER, OverlayPlacement, TransientOverlayKind,
    active_transient_overlay_kind, anchored_overlay, dismiss_other_transient_overlays,
    popover_surface, register_entity_overlay, unregister_transient_overlay,
};
use crate::overlay_transition::{AnimatedPresence, OverlayMotion};
use crate::scroll_area::ScrollArea;
use crate::styled_ext::{StyledExt, h_between, h_between_gap, h_flex, h_stack, text_el, v_stack};
use crate::theme::{ActiveTheme, Theme};

/// Copyable mount snapshot produced by `HoverPopoverController::mount_state`.
#[derive(Clone, Copy, Debug)]
pub struct HoverPopoverMount {
    bounds: Bounds<Pixels>,
    is_open: bool,
    open_epoch: u64,
}

impl HoverPopoverMount {
    pub fn render_anchored(
        self,
        anim_id: &'static str,
        attach: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
        viewport_margin: Pixels,
        content: AnyElement,
    ) -> AnyElement {
        anchored_overlay(
            (anim_id, self.open_epoch as usize),
            OverlayPlacement::Attached {
                target: self.bounds,
                corner: attach,
                anchor,
                offset,
            },
            self.is_open,
            OVERLAY_PRIORITY_POPOVER,
            viewport_margin,
            content,
        )
    }

    pub fn render_above_right(
        self,
        anim_id: &'static str,
        viewport_margin: Pixels,
        content: AnyElement,
    ) -> AnyElement {
        self.render_anchored(
            anim_id,
            Anchor::TopRight,
            Anchor::BottomRight,
            point(px(0.0), px(-8.0)),
            viewport_margin,
            content,
        )
    }
}

/// Reusable hover-triggered popover state machine embedded inside a leaf GPUI view.
pub struct HoverPopoverController {
    trigger_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    presence: AnimatedPresence<Bounds<Pixels>>,
    open_delay: Duration,
    close_delay: Duration,
    open_task: Option<Task<()>>,
    close_task: Option<Task<()>>,
}

impl HoverPopoverController {
    pub fn new(open_delay: Duration, close_delay: Duration) -> Self {
        Self {
            trigger_bounds: Rc::new(Cell::new(None)),
            presence: AnimatedPresence::closed(),
            open_delay,
            close_delay,
            open_task: None,
            close_task: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.presence.is_open()
    }

    pub fn is_mounted(&self) -> bool {
        self.presence.is_mounted()
    }

    pub fn set_trigger_bounds(&self, bounds: Bounds<Pixels>) {
        self.trigger_bounds.set(Some(bounds));
    }

    pub fn bounds_probe(&self) -> AnyElement {
        let cell = Rc::clone(&self.trigger_bounds);
        canvas(move |bounds, _, _| cell.set(Some(bounds)), |_, _, _, _| {})
            .absolute()
            .inset_0()
            .into_any_element()
    }

    pub fn cancel_open_timer(&mut self) {
        self.open_task = None;
    }

    pub fn cancel_close_timer(&mut self) {
        self.close_task = None;
    }

    pub fn cancel_timers(&mut self) {
        self.open_task = None;
        self.close_task = None;
    }

    pub fn open_now<V: 'static>(&mut self, cx: &mut Context<V>) -> bool {
        self.open_internal(None, cx)
    }

    fn open_internal<V: 'static>(
        &mut self,
        project: Option<fn(&mut V) -> &mut Self>,
        cx: &mut Context<V>,
    ) -> bool {
        self.cancel_timers();

        let Some(bounds) = self.trigger_bounds.get() else {
            return false;
        };

        if !self.presence.is_open() {
            self.presence.open(bounds, cx);

            let entity = cx.entity();

            if let Some(project) = project {
                register_entity_overlay(
                    TransientOverlayKind::HoverPopover,
                    SharedString::new_static("hover-popover"),
                    &entity,
                    move |view, cx| {
                        let ctrl = project(view);
                        let was = ctrl.is_open();
                        ctrl.close(project, cx);
                        was
                    },
                    cx,
                );
            } else {
                dismiss_other_transient_overlays(entity.entity_id(), cx);
            }

            return true;
        }

        false
    }

    fn spawn_timer<V: 'static>(
        delay: Duration,
        project: fn(&mut V) -> &mut Self,
        on_fire: impl FnOnce(&mut Self, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |view, cx| on_fire(project(view), cx));
        })
    }

    pub fn schedule_open<V: 'static>(
        &mut self,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) -> bool {
        self.cancel_close_timer();

        if self.presence.is_open() {
            return false;
        }

        if active_transient_overlay_kind(cx)
            .is_some_and(|kind| kind != TransientOverlayKind::HoverPopover)
        {
            return false;
        }

        if self.open_delay.is_zero() {
            return self.open_internal(Some(project), cx);
        }

        if self.open_task.is_some() {
            return false;
        }

        self.open_task = Some(Self::spawn_timer(
            self.open_delay,
            project,
            move |ctrl, cx| {
                ctrl.open_task = None;

                if active_transient_overlay_kind(cx)
                    .is_none_or(|kind| kind == TransientOverlayKind::HoverPopover)
                {
                    ctrl.open_internal(Some(project), cx);
                }
            },
            cx,
        ));

        false
    }

    pub fn schedule_close<V: 'static>(
        &mut self,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        self.cancel_timers();

        if !self.presence.is_open() {
            return;
        }

        self.close_task = Some(Self::spawn_timer(
            self.close_delay,
            project,
            move |ctrl, cx| {
                ctrl.close_task = None;
                ctrl.close(project, cx);
            },
            cx,
        ));
    }

    pub fn close<V: 'static>(&mut self, project: fn(&mut V) -> &mut Self, cx: &mut Context<V>) {
        self.cancel_timers();

        unregister_transient_overlay(
            cx.entity().entity_id(),
            TransientOverlayKind::HoverPopover,
            cx,
        );

        if self.presence.is_open() {
            self.presence.close(
                OverlayMotion::POPOVER_EXIT_DURATION,
                move |view| &mut project(view).presence,
                cx,
            );
        }
    }

    pub fn close_immediately<V: 'static>(&mut self, cx: &mut Context<V>) {
        self.cancel_timers();

        unregister_transient_overlay(
            cx.entity().entity_id(),
            TransientOverlayKind::HoverPopover,
            cx,
        );

        self.presence.close_immediately(cx);
    }

    pub fn on_trigger_hover<V: 'static>(
        &mut self,
        hovered: bool,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) -> bool {
        if hovered {
            self.schedule_open(project, cx)
        } else {
            self.schedule_close(project, cx);
            false
        }
    }

    pub fn on_popover_hover<V: 'static>(
        &mut self,
        hovered: bool,
        project: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        if hovered {
            self.cancel_close_timer();
        } else {
            self.schedule_close(project, cx);
        }
    }

    pub fn mount_state(&self) -> Option<HoverPopoverMount> {
        let (&bounds, is_open) = self.presence.current()?;

        Some(HoverPopoverMount {
            bounds,
            is_open,
            open_epoch: self.presence.open_epoch(),
        })
    }

    pub fn render_anchored(
        &self,
        anim_id: &'static str,
        attach: Anchor,
        anchor: Anchor,
        offset: Point<Pixels>,
        viewport_margin: Pixels,
        content: impl FnOnce() -> AnyElement,
    ) -> Option<AnyElement> {
        self.mount_state()
            .map(|m| m.render_anchored(anim_id, attach, anchor, offset, viewport_margin, content()))
    }

    pub fn render_above_right(
        &self,
        anim_id: &'static str,
        viewport_margin: Pixels,
        content: impl FnOnce() -> AnyElement,
    ) -> Option<AnyElement> {
        self.mount_state()
            .map(|m| m.render_above_right(anim_id, viewport_margin, content()))
    }
}

/// Standard rounded popover card surface with debug selector, occlusion, and click capture.
pub fn hover_popover_card(id: &'static str, theme: &Theme, width: Pixels) -> Stateful<Div> {
    popover_surface(theme)
        .id(id)
        .debug_selector(move || id.to_string())
        .flex()
        .flex_col()
        .w(width)
        .overflow_hidden()
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
}

/// Flex trigger wrapper pairing `trigger` with an optional anchored hover popover overlay.
pub fn wrap_hover_popover(trigger: impl IntoElement, popover: Option<AnyElement>) -> Div {
    h_flex()
        .flex_shrink_0()
        .child(trigger)
        .when_some(popover, |c, overlay| c.child(overlay))
}

type PopoverClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type PopoverHoverHandler = Box<dyn Fn(&bool, &mut Window, &mut App) + 'static>;

/// Optional clickable footer link `(id, label, on_click)` rendered at the bottom of a hover popover.
pub type PopoverFooterLink = (&'static str, SharedString, PopoverClickHandler);

#[allow(clippy::too_many_arguments)]
fn hover_popover_frame(
    id: &'static str,
    width: Pixels,
    header_left: impl IntoElement,
    header_right: Option<AnyElement>,
    body: AnyElement,
    footer: Option<PopoverFooterLink>,
    on_hover: impl Fn(&bool, &mut Window, &mut App) + 'static,
    theme: &Theme,
) -> AnyElement {
    let header = h_between_gap(8.0)
        .pad_xy(12.0, 8.0)
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(header_left)
        .when_some(header_right, |h, right| h.child(right));

    hover_popover_card(id, theme, width)
        .on_hover(on_hover)
        .child(header)
        .child(body)
        .when_some(footer, |card, (footer_id, footer_label, on_click)| {
            let (hover_bg, fg_primary, fg_muted) =
                (theme.bg_control_hover, theme.fg_primary, theme.fg_muted);
            let footer_group = SharedString::new_static("nmd-hover-popover-footer");

            card.child(
                h_between()
                    .id(footer_id)
                    .group(footer_group.clone())
                    .w_full()
                    .pad_xy(12.0, 8.0)
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_frame)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(fg_primary))
                    .on_click(move |event, window, cx| on_click(event, window, cx))
                    .child(footer_label)
                    .child(
                        Icon::new(IconName::ChevronRight)
                            .size(px(13.0))
                            .color(fg_muted)
                            .group_hover_color(footer_group, fg_primary),
                    ),
            )
        })
        .into_any_element()
}

/// Declarative hover popover frame providing standard width, scrollable body, header, and footer.
#[derive(IntoElement)]
pub struct HoverPopoverFrame {
    id: &'static str,
    body_id: ElementId,
    width: Pixels,
    max_body_height: Pixels,
    body_gap: f32,
    header_left: Option<AnyElement>,
    header_right: Option<AnyElement>,
    children: Vec<AnyElement>,
    footer: Option<PopoverFooterLink>,
    on_hover: Option<PopoverHoverHandler>,
}

impl HoverPopoverFrame {
    pub const DEFAULT_WIDTH_PX: f32 = 296.0;

    pub const DEFAULT_MAX_BODY_HEIGHT_PX: f32 = 384.0;

    pub const DEFAULT_CLOSE_DELAY: Duration = Duration::from_millis(120);

    pub fn new(id: &'static str, body_id: impl Into<ElementId>) -> Self {
        Self {
            id,
            body_id: body_id.into(),
            width: px(Self::DEFAULT_WIDTH_PX),
            max_body_height: px(Self::DEFAULT_MAX_BODY_HEIGHT_PX),
            body_gap: 10.0,
            header_left: None,
            header_right: None,
            children: Vec::new(),
            footer: None,
            on_hover: None,
        }
    }

    pub fn width(mut self, width: Pixels) -> Self {
        self.width = width;
        self
    }

    pub fn max_body_height(mut self, height: Pixels) -> Self {
        self.max_body_height = height;
        self
    }

    pub fn body_gap(mut self, gap_px: f32) -> Self {
        self.body_gap = gap_px;
        self
    }

    pub fn header_left(mut self, left: impl IntoElement) -> Self {
        self.header_left = Some(left.into_any_element());
        self
    }

    pub fn header_right(mut self, right: impl IntoElement) -> Self {
        self.header_right = Some(right.into_any_element());
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    pub fn footer(
        mut self,
        id: &'static str,
        label: impl Into<SharedString>,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.footer = Some((id, label.into(), Box::new(on_click)));
        self
    }

    pub fn on_hover(mut self, handler: impl Fn(&bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_hover = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for HoverPopoverFrame {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let viewport_cap = px((f32::from(window.viewport_size().height) - 120.0).max(120.0));
        let max_body_height = self.max_body_height.min(viewport_cap);

        let body = ScrollArea::bounded(self.body_id, max_body_height)
            .gap(px(self.body_gap))
            .pad_xy(12.0, 10.0)
            .children(self.children);

        let header_left = self.header_left.unwrap_or_else(|| div().into_any_element());
        let on_hover = self.on_hover;

        hover_popover_frame(
            self.id,
            self.width,
            header_left,
            self.header_right,
            body.into_any_element(),
            self.footer,
            move |hovered, window, cx| {
                if let Some(handler) = &on_hover {
                    handler(hovered, window, cx);
                }
            },
            theme,
        )
    }
}

/// Top-bordered labeled section container shared by breakdown hover popovers.
pub fn popover_kv_section(title: impl Into<SharedString>, theme: &Theme) -> Div {
    v_stack(5.0)
        .pt(px(8.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .child(text_el(10.0, theme.fg_muted, title.into()).font_weight(FontWeight::MEDIUM))
}

/// Horizontal key-value row with a truncating left slot and a monospace right-aligned value.
pub fn popover_kv_row(
    left: impl IntoElement,
    value: impl Into<SharedString>,
    primary_value: bool,
    theme: &Theme,
) -> Div {
    let value_color = if primary_value {
        theme.fg_primary
    } else {
        theme.fg_muted
    };

    h_between_gap(8.0).text_size(px(11.0)).child(left).child(
        div()
            .flex_shrink_0()
            .font_family(theme.mono_font_family.clone())
            .text_color(value_color)
            .child(value.into()),
    )
}

pub fn popover_loading_row(label: impl Into<SharedString>, theme: &Theme) -> Div {
    h_stack(8.0)
        .py(px(5.0))
        .text_size(px(12.0))
        .text_color(theme.fg_muted)
        .child(Spinner::new().size(px(13.0)).color(theme.fg_muted))
        .child(label.into())
}

pub fn popover_empty_state(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    theme: &Theme,
) -> Div {
    v_stack(4.0)
        .py(px(3.0))
        .child(text_el(12.0, theme.fg_primary, title.into()).font_weight(FontWeight::MEDIUM))
        .child(text_el(11.0, theme.fg_muted, description.into()))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use gpui::{AppContext, Bounds, SharedString, TestAppContext, point, px, size};

    use super::HoverPopoverController;
    use crate::overlay_host::{
        TransientOverlayKind, active_transient_overlay_kind, dismiss_active_transient_overlay,
        register_entity_overlay, unregister_transient_overlay,
    };

    struct HoverHost {
        popover: HoverPopoverController,
    }

    struct ClickHost {
        dismissed: Rc<Cell<bool>>,
    }

    #[gpui::test]
    async fn hover_popover_yields_to_click_overlay_and_replaces_other_hover(
        cx: &mut TestAppContext,
    ) {
        let bounds = Bounds::new(point(px(10.0), px(10.0)), size(px(24.0), px(24.0)));
        let host_a = cx.new(|_| HoverHost {
            popover: HoverPopoverController::new(Duration::ZERO, Duration::from_millis(50)),
        });
        let host_b = cx.new(|_| HoverHost {
            popover: HoverPopoverController::new(Duration::ZERO, Duration::from_millis(50)),
        });
        let click_dismissed = Rc::new(Cell::new(false));
        let click_host = cx.new(|_| ClickHost {
            dismissed: Rc::clone(&click_dismissed),
        });

        // Opening host_a succeeds; opening host_b closes host_a.
        host_a.update(cx, |h, cx| {
            h.popover.set_trigger_bounds(bounds);
            assert!(h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(h.popover.is_open());
        });

        host_b.update(cx, |h, cx| {
            h.popover.set_trigger_bounds(bounds);
            assert!(h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(h.popover.is_open());
        });

        assert!(host_a.read_with(cx, |h, _| !h.popover.is_open()));

        // Registering a click-triggered dropdown closes host_b and blocks hover opening.
        let click_entity = click_host.clone();

        cx.update(|cx| {
            register_entity_overlay(
                TransientOverlayKind::Dropdown,
                SharedString::new_static("test-click-dropdown"),
                &click_entity,
                |c: &mut ClickHost, _| {
                    let was = !c.dismissed.get();
                    c.dismissed.set(true);
                    was
                },
                cx,
            );
        });

        assert!(host_b.read_with(cx, |h, _| !h.popover.is_open()));

        host_a.update(cx, |h, cx| {
            assert!(!h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(!h.popover.is_open());
        });

        // Unregistering the click overlay lets hover popovers open again.
        let click_id = click_host.entity_id();
        cx.update(|cx| unregister_transient_overlay(click_id, TransientOverlayKind::Dropdown, cx));

        host_a.update(cx, |h, cx| {
            assert!(h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(h.popover.is_open());
        });

        cx.update(|cx| {
            assert!(dismiss_active_transient_overlay(cx));
        });
        assert!(host_a.read_with(cx, |h, _| !h.popover.is_open()));
        assert!(!click_dismissed.get());
    }

    #[gpui::test]
    async fn rehovering_open_popover_and_querying_overlay_during_update_does_not_reenter(
        cx: &mut TestAppContext,
    ) {
        let bounds = Bounds::new(point(px(10.0), px(10.0)), size(px(24.0), px(24.0)));
        let host = cx.new(|_| HoverHost {
            popover: HoverPopoverController::new(Duration::ZERO, Duration::from_millis(120)),
        });

        host.update(cx, |h, cx| {
            h.popover.set_trigger_bounds(bounds);
            assert!(h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(h.popover.is_open());

            // Querying the global overlay coordinator while the owning entity is leased must not
            // re-entrantly call `Entity::read(cx)` on `host`.
            assert_eq!(
                active_transient_overlay_kind(cx),
                Some(TransientOverlayKind::HoverPopover)
            );

            // Leaving the trigger starts the close timer while leaving the popover open; moving
            // back onto the trigger cancels the timer without re-entrantly reading `host`.
            assert!(!h.popover.on_trigger_hover(false, |h| &mut h.popover, cx));
            assert!(h.popover.is_open());
            assert!(!h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(h.popover.is_open());
        });
    }

    #[gpui::test]
    async fn same_entity_dropdown_blocks_hover_popover_without_reentering_entity_read(
        cx: &mut TestAppContext,
    ) {
        struct DualOverlayHost {
            dropdown_open: bool,
            popover: HoverPopoverController,
        }

        let bounds = Bounds::new(point(px(10.0), px(10.0)), size(px(24.0), px(24.0)));
        let dual = cx.new(|_| DualOverlayHost {
            dropdown_open: false,
            popover: HoverPopoverController::new(Duration::ZERO, Duration::from_millis(120)),
        });

        // Open a click-triggered dropdown on `dual`, then hover `dual`'s hover popover trigger.
        // The dropdown must remain open and registered, and the hover popover must stay closed
        // without re-entrantly reading `dual`.
        dual.update(cx, |h, cx| {
            h.dropdown_open = true;
            h.popover.set_trigger_bounds(bounds);

            register_entity_overlay(
                TransientOverlayKind::Dropdown,
                SharedString::new_static("dual-host-dropdown"),
                &cx.entity(),
                |this: &mut DualOverlayHost, _| {
                    let was = this.dropdown_open;
                    this.dropdown_open = false;
                    was
                },
                cx,
            );

            assert!(!h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(h.dropdown_open);
            assert!(!h.popover.is_open());

            // Closing the inactive hover popover must not accidentally unregister the same
            // entity's open dropdown.
            h.popover.close_immediately(cx);
            assert_eq!(
                active_transient_overlay_kind(cx),
                Some(TransientOverlayKind::Dropdown)
            );
        });

        cx.read(|cx| {
            assert_eq!(
                active_transient_overlay_kind(cx),
                Some(TransientOverlayKind::Dropdown)
            );
        });

        // Closing and unregistering the dropdown allows the hover popover on the same entity to open.
        dual.update(cx, |h, cx| {
            h.dropdown_open = false;

            unregister_transient_overlay(
                cx.entity().entity_id(),
                TransientOverlayKind::Dropdown,
                cx,
            );

            assert!(h.popover.on_trigger_hover(true, |h| &mut h.popover, cx));
            assert!(h.popover.is_open());
        });

        cx.read(|cx| {
            assert_eq!(
                active_transient_overlay_kind(cx),
                Some(TransientOverlayKind::HoverPopover)
            );
        });
    }
}
