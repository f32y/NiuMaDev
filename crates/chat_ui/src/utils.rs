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
    Badge, Button, Icon, IconName, ScrollArea, SurfaceRim, Theme, UiTone, h_between, h_flex,
    h_stack, tooltip_text, v_flex,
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

/// Single-style text container with explicit font size and foreground color.
pub(crate) fn text_el(size_px: f32, color: Hsla, text: impl IntoElement) -> Div {
    div().text_size(px(size_px)).text_color(color).child(text)
}

/// Single-line truncating text element (`min_w_0 + truncate`) with font size and color.
pub(crate) fn trunc_text(size_px: f32, color: Hsla, text: impl IntoElement) -> Div {
    text_el(size_px, color, text).min_w_0().truncate()
}

/// Non-shrinking label element (`flex_shrink_0`) with font size and color.
pub(crate) fn shrink0_text(size_px: f32, color: Hsla, text: impl IntoElement) -> Div {
    text_el(size_px, color, text).flex_shrink_0()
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

/// Standard sheet header bar (`px 14, py 10, border_b_1`) shared by inspector sheets.
pub(crate) fn sheet_header_bar(
    left: impl IntoElement,
    right: impl IntoElement,
    theme: &Theme,
) -> Div {
    h_between()
        .gap(px(10.0))
        .w_full()
        .px(px(14.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(left)
        .child(right)
}

/// Elevated rounded card shell with 1px border, drop shadow, and subtle inset hairline rim.
pub(crate) fn card_shell(radius_px: f32, border_color: Hsla, bg: Hsla, theme: &Theme) -> Div {
    v_flex()
        .relative()
        .w_full()
        .rounded(px(radius_px))
        .border_1()
        .border_color(border_color)
        .bg(bg)
        .shadow(theme.shadow_card.clone())
        .overflow_hidden()
        .child(SurfaceRim::inset_hairline(
            px(radius_px),
            theme.surface_hairline,
        ))
}

/// Flat rounded container with 1px border and clipped overflow used for code boxes and sub-cards.
pub(crate) fn inset_card(radius_px: f32, border_color: Hsla, bg: Hsla) -> Div {
    v_flex()
        .w_full()
        .rounded(px(radius_px))
        .border_1()
        .border_color(border_color)
        .bg(bg)
        .overflow_hidden()
}

/// Compact rounded-full status or counter pill.
pub(crate) fn pill_chip(label: SharedString, fg: Hsla, bg: Hsla) -> Div {
    div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(1.5))
        .rounded_full()
        .bg(bg)
        .text_size(px(11.0))
        .line_height(px(14.0))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .child(label)
}

/// Bordered metadata chip supporting standard UI or monospace typography.
pub(crate) fn meta_pill(label: SharedString, mono: bool, theme: &Theme) -> Div {
    let mut el = div()
        .flex_shrink_0()
        .px(px(6.0))
        .py(px(1.5))
        .rounded(px(5.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_panel)
        .line_height(px(14.0))
        .text_color(theme.fg_secondary)
        .child(label);

    if mono {
        el = el
            .font_family(theme.mono_font_family.clone())
            .text_size(px(10.5));
    } else {
        el = el.text_size(px(11.0));
    }

    el
}

/// Centered square icon tile with tinted background used in artifact and feed cards.
pub(crate) fn icon_badge_box(
    box_size: f32,
    radius: f32,
    bg: Hsla,
    icon: IconName,
    icon_size: f32,
    fg: Hsla,
) -> Div {
    h_flex()
        .justify_center()
        .size(px(box_size))
        .rounded(px(radius))
        .bg(bg)
        .flex_shrink_0()
        .child(Icon::new(icon).size(px(icon_size)).color(fg))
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
        .px(px(pad_x))
        .py(px(pad_y))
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
        h_flex()
            .id(id)
            .justify_center()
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

/// Full-width border-top centered expand/collapse footer strip for bounded cards and lists.
#[allow(clippy::too_many_arguments)]
pub(crate) fn expand_footer_bar(
    id: impl Into<ElementId>,
    selector: impl Fn() -> String + 'static,
    label: SharedString,
    icon: Option<IconName>,
    height: f32,
    text_size: f32,
    fg: Hsla,
    hover_bg: Hsla,
    hover_fg: Option<Hsla>,
    theme: &Theme,
) -> Stateful<Div> {
    let mut bar = h_stack(5.0)
        .id(id)
        .debug_selector(selector)
        .justify_center()
        .w_full()
        .h(px(height))
        .border_t_1()
        .border_color(theme.border_subtle)
        .text_size(px(text_size))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .cursor_pointer()
        .hover(move |s| {
            let s = s.bg(hover_bg);

            match hover_fg {
                Some(color) => s.text_color(color),
                None => s,
            }
        });

    if let Some(icon) = icon {
        bar = bar.child(Icon::new(icon).size(px(12.0)).color(theme.fg_muted));
    }

    bar.child(label)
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
        .px(px(10.0))
        .py(px(8.0))
        .child(
            div()
                .w_full()
                .min_w_0()
                .font_family(theme.mono_font_family.clone())
                .text_size(px(11.5))
                .line_height(px(17.0))
                .text_color(color)
                .child(text),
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
