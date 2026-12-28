//! Shared GPUI view utilities and compact card primitives reused across `nmd_chat_ui`.

use std::time::Duration;

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, ElementId, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, Stateful, StatefulInteractiveElement,
    Styled, Task, Window, div, px,
};
#[cfg(test)]
use nmd_base::id::SubagentId;
#[cfg(test)]
use nmd_protocol::chat::{SubagentStatus, SubagentSummary};
use nmd_ui::{
    Badge, Button, Icon, IconName, ScrollArea, StyledExt, Theme, UiTone, center_box, h_between,
    text_el, tooltip_text,
};

use crate::disclosures::DisclosureState;

/// Keeps a 1-second periodic UI refresh ticker alive while `should_tick(this)` is true,
/// cancelling the task automatically as soon as the entity stops ticking or is dropped.
pub(crate) fn sync_elapsed_ticker<T: 'static>(
    this: &mut T,
    cx: &mut Context<T>,
    slot: fn(&mut T) -> &mut Option<Task<()>>,
    should_tick: fn(&T) -> bool,
) {
    if !should_tick(this) {
        *slot(this) = None;
        return;
    }
    if slot(this).is_some() {
        return;
    }

    *slot(this) = Some(cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;

            let keep_running = this
                .update(cx, |this, cx| {
                    if !should_tick(this) {
                        *slot(this) = None;
                        return false;
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);

            if !keep_running {
                break;
            }
        }
    }));
}

/// Attaches a left-click handler that stops event propagation on mouse-down and click.
pub(crate) fn on_stop_click(
    el: Stateful<Div>,
    prevent_default: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    el.on_mouse_down(MouseButton::Left, move |_, window, cx| {
        if prevent_default {
            window.prevent_default();
        }
        cx.stop_propagation();
    })
    .on_click(move |ev, window, cx| {
        cx.stop_propagation();
        on_click(ev, window, cx);
    })
}

/// Muted section title paired with a right-aligned count [`Badge`].
pub(crate) fn section_count_header(
    title: SharedString,
    count: usize,
    tone: UiTone,
    pad_x: f32,
    pad_y: f32,
    theme: &Theme,
) -> Div {
    h_between()
        .pad_xy(pad_x, pad_y)
        .child(text_el(11.0, theme.fg_muted, title).font_weight(FontWeight::SEMIBOLD))
        .child(Badge::new(count.to_string()).tone(tone))
}

/// Square clickable icon action button that stops click propagation to parent card rows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn card_icon_action_btn(
    id: impl Into<ElementId>,
    debug_selector: Option<Box<dyn Fn() -> String + 'static>>,
    box_size: f32,
    radius: f32,
    icon: IconName,
    icon_size: f32,
    icon_color: Hsla,
    hover_bg: Hsla,
    tooltip: SharedString,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let mut btn = on_stop_click(
        center_box()
            .id(id)
            .size(px(box_size))
            .rounded(px(radius))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .tooltip(tooltip_text(tooltip))
            .child(Icon::new(icon).size(px(icon_size)).color(icon_color)),
        false,
        on_click,
    );

    if let Some(selector) = debug_selector {
        btn = btn.debug_selector(selector);
    }

    btn
}

/// Hover-revealed danger Square stop button shared by running task and subagent rows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hover_stop_action_btn(
    id: impl Into<ElementId>,
    debug_selector: Option<Box<dyn Fn() -> String + 'static>>,
    hover_group: SharedString,
    box_size: f32,
    icon_size: f32,
    radius: f32,
    tooltip: SharedString,
    theme: &Theme,
    on_stop: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    card_icon_action_btn(
        id,
        debug_selector,
        box_size,
        radius,
        IconName::Square,
        icon_size,
        theme.danger,
        theme.danger_soft,
        tooltip,
        move |_ev, window, cx| on_stop(window, cx),
    )
    .opacity(0.0)
    .group_hover(hover_group, |s| s.opacity(1.0))
    .into_any_element()
}

/// Wraps a `CollapsibleReveal` child in a full-width container tagged with `debug_selector`.
pub(crate) fn disclosure_reveal_box(
    selector: impl Fn() -> String + 'static,
    reveal_id: impl Into<SharedString>,
    disclosure: DisclosureState,
    body: impl IntoElement,
) -> AnyElement {
    div()
        .w_full()
        .debug_selector(selector)
        .child(disclosure.reveal(reveal_id, body))
        .into_any_element()
}

/// Scrollable monospace content area styled for inline command outputs and logs.
pub(crate) fn scrollable_mono_box(
    scroll_id: impl Into<SharedString>,
    max_height: f32,
    text: SharedString,
    color: Hsla,
    theme: &Theme,
) -> AnyElement {
    ScrollArea::keyed(scroll_id.into())
        .max_h(px(max_height))
        .pad_xy(10.0, 8.0)
        .child(
            text_el(11.5, color, text)
                .w_full()
                .min_w_0()
                .font_family(theme.mono_font_family.clone())
                .line_height(px(17.0)),
        )
        .into_any_element()
}

/// Constructs a stop-propagation [`Button`] wired to a zero-arg window/app callback.
pub(crate) fn stop_prop_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id, label)
        .stop_propagation()
        .on_click(move |_ev, window, cx| on_click(window, cx))
}

#[cfg(test)]
pub(crate) fn test_subagent_summary(
    id: &str,
    parent: Option<&str>,
    label: &str,
    status: SubagentStatus,
) -> SubagentSummary {
    SubagentSummary {
        subagent_id: SubagentId::from(id),
        parent_subagent_id: parent.map(SubagentId::from),
        turn: 1,
        label: label.to_string(),
        agent_type: None,
        model: None,
        effort: None,
        status,
        started_at_ms: 0,
        settled_at_ms: None,
        tokens: None,
        tool_count: None,
        current_operation: None,
        last_message: None,
        error: None,
        is_background: false,
        can_stop: false,
        has_transcript: true,
    }
}
