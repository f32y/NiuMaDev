//! Shared hover-triggered popover controller and surface chrome for isolated leaf triggers.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, App, Bounds, ClickEvent, Context, Div, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, Point, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Task, Window, canvas, div, point, px,
};

use crate::assets::IconName;
use crate::icon::{Icon, Spinner};
use crate::overlay_host::{
    OVERLAY_PRIORITY_POPOVER, OverlayPlacement, anchored_overlay, popover_surface,
};
use crate::overlay_transition::{AnimatedPresence, OverlayMotion};
use crate::styled_ext::{h_between, h_flex, h_stack, v_stack};
use crate::theme::Theme;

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
        self.cancel_timers();

        let Some(bounds) = self.trigger_bounds.get() else {
            return false;
        };

        if !self.presence.is_open() {
            self.presence.open(bounds, cx);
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

        if self.open_delay.is_zero() {
            return self.open_now(cx);
        }

        if self.presence.is_open() || self.open_task.is_some() {
            return false;
        }

        self.open_task = Some(Self::spawn_timer(
            self.open_delay,
            project,
            |ctrl, cx| {
                ctrl.open_task = None;
                ctrl.open_now(cx);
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

/// Optional clickable footer link `(id, label, on_click)` rendered at the bottom of a hover popover.
pub type PopoverFooterLink = (&'static str, SharedString, PopoverClickHandler);

/// Renders a standard bordered hover popover frame with header, scrollable body, and optional footer link.
#[allow(clippy::too_many_arguments)]
pub fn hover_popover_frame(
    id: &'static str,
    width: Pixels,
    header_left: impl IntoElement,
    header_right: Option<AnyElement>,
    body: AnyElement,
    footer: Option<PopoverFooterLink>,
    on_hover: impl Fn(&bool, &mut Window, &mut App) + 'static,
    theme: &Theme,
) -> AnyElement {
    let header = h_between()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(header_left)
        .when_some(header_right, |h, right| h.child(right));

    hover_popover_card(id, theme, width)
        .on_hover(on_hover)
        .child(header)
        .child(body)
        .when_some(footer, |card, (footer_id, footer_label, on_click)| {
            let (hover_bg, fg_primary) = (theme.bg_control_hover, theme.fg_primary);

            card.child(
                h_between()
                    .id(footer_id)
                    .w_full()
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .bg(theme.bg_frame)
                    .text_size(px(11.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_muted)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(fg_primary))
                    .on_click(move |event, window, cx| on_click(event, window, cx))
                    .child(footer_label)
                    .child(Icon::new(IconName::ChevronRight).size(px(13.0))),
            )
        })
        .into_any_element()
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
        .child(
            div()
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(title.into()),
        )
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.fg_muted)
                .child(description.into()),
        )
}
