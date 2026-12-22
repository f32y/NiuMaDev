//! Onyx-styled inline HTML preview cards shared by built-in `html_render` tool outputs and
//! Markdown ```` ```html ```` code blocks.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_base::format::format_byte_size;
use nmd_i18n::tr;
use nmd_protocol::chat::{HtmlRenderRef, clamp_html_render_height};
use nmd_ui::{ActiveTheme, Icon, IconName, Spinner, Theme, tooltip_text};

use super::manager::{HtmlFramePhase, HtmlFrameSnapshot, HtmlFrameSource};

/// User-triggered lifecycle actions emitted by inline HTML preview cards.
#[derive(Clone, Debug)]
pub enum HtmlPreviewAction {
    Open {
        key: SharedString,
        source: HtmlFrameSource,
    },
    Close {
        key: SharedString,
    },
    Reload {
        key: SharedString,
    },
}

pub type HtmlPreviewActionHandler = Rc<dyn Fn(HtmlPreviewAction, &mut Window, &mut App)>;

pub type HtmlCopyHandler = Rc<dyn Fn(SharedString, &mut Window, &mut App)>;

/// Builds the namespaced toggle key stored in `ChatView::markdown_view_toggles` for a built-in
/// `html_render` tool artifact attached to `row_key`.
pub fn tool_html_render_toggle_key(row_key: &str, render_id: &str) -> SharedString {
    SharedString::from(format!("{row_key}-html-{render_id}"))
}

/// Renders one built-in `html_render` artifact card inside a `WorkGroupRow`.
///
/// By default (`is_open == false`) this renders a lightweight GPUI placeholder card with a manual
/// **Preview** trigger and loads zero WebView resources.
#[allow(clippy::too_many_arguments)]
pub fn render_tool_html_render_card(
    row_key: &str,
    render: &HtmlRenderRef,
    is_open: bool,
    snapshot: Option<HtmlFrameSnapshot>,
    cached_height: Option<u32>,
    on_action: Option<&HtmlPreviewActionHandler>,
    on_copy: Option<&HtmlCopyHandler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let toggle_key = tool_html_render_toggle_key(row_key, render.render_id.as_str());
    let hover_bg = theme.bg_control_hover;
    let accent_soft = theme.accent_soft;

    let mut header_left = div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .min_w_0()
        .flex_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(px(6.0))
                .bg(theme.accent_soft)
                .flex_shrink_0()
                .child(
                    Icon::new(IconName::Globe)
                        .size(px(12.5))
                        .color(theme.accent),
                ),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .child(render.title.clone()),
        );

    if render.byte_length > 0 {
        let size_label = format_byte_size(render.byte_length);

        header_left = header_left.child(
            div()
                .flex_shrink_0()
                .px(px(6.0))
                .py(px(1.0))
                .rounded(px(5.0))
                .bg(theme.bg_control)
                .text_size(px(10.5))
                .text_color(theme.fg_muted)
                .child(size_label),
        );
    }

    let mut header_actions = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

    if is_open {
        let is_ready = snapshot
            .as_ref()
            .is_some_and(|s| matches!(s.phase, HtmlFramePhase::Ready(_)));

        if is_ready && let Some(handler) = on_action.cloned() {
            let reload_key = toggle_key.clone();
            let reload_id = SharedString::from(format!("{toggle_key}-reload"));
            let reload_debug = reload_id.clone();

            header_actions = header_actions.child(
                div()
                    .id(reload_id)
                    .debug_selector(move || reload_debug.to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(tr!(cx, "html_preview.reload")))
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        handler(
                            HtmlPreviewAction::Reload {
                                key: reload_key.clone(),
                            },
                            window,
                            cx,
                        );
                    })
                    .child(
                        Icon::new(IconName::RotateCcw)
                            .size(px(12.5))
                            .color(theme.fg_muted),
                    ),
            );
        }

        if let Some(raw_html) = snapshot.as_ref().and_then(|s| s.raw_html.clone())
            && let Some(copy_cb) = on_copy.cloned()
        {
            let copy_id = SharedString::from(format!("{toggle_key}-copy"));
            let copy_debug = copy_id.clone();

            header_actions = header_actions.child(
                div()
                    .id(copy_id)
                    .debug_selector(move || copy_debug.to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(24.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(tooltip_text(tr!(cx, "html_preview.copy_source")))
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        copy_cb(raw_html.clone(), window, cx);
                    })
                    .child(
                        Icon::new(IconName::Copy)
                            .size(px(12.5))
                            .color(theme.fg_muted),
                    ),
            );
        }

        let hide_id = SharedString::from(format!("{toggle_key}-hide"));
        let hide_debug = hide_id.clone();

        let mut hide_btn = div()
            .id(hide_id)
            .debug_selector(move || hide_debug.to_string())
            .flex()
            .items_center()
            .gap(px(4.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .bg(theme.bg_control)
            .border_1()
            .border_color(theme.border_subtle)
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .child(
                Icon::new(IconName::EyeOff)
                    .size(px(12.0))
                    .color(theme.fg_muted),
            )
            .child(tr!(cx, "html_preview.hide_btn"));

        if let Some(handler) = on_action.cloned() {
            let close_key = toggle_key.clone();

            hide_btn = hide_btn
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    handler(
                        HtmlPreviewAction::Close {
                            key: close_key.clone(),
                        },
                        window,
                        cx,
                    );
                });
        }

        header_actions = header_actions.child(hide_btn);
    } else {
        let open_id = SharedString::from(format!("{toggle_key}-preview"));
        let open_debug = open_id.clone();

        let mut preview_btn = div()
            .id(open_id)
            .debug_selector(move || open_debug.to_string())
            .flex()
            .items_center()
            .gap(px(5.0))
            .h(px(26.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(accent_soft)
            .border_1()
            .border_color(theme.accent.opacity(0.32))
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.accent)
            .cursor_pointer()
            .hover(move |s| s.bg(accent_soft.opacity(0.85)))
            .child(Icon::new(IconName::Eye).size(px(12.5)).color(theme.accent))
            .child(tr!(cx, "html_preview.preview_btn"));

        if let Some(handler) = on_action.cloned() {
            let open_key = toggle_key.clone();
            let source = HtmlFrameSource::ToolRender(render.clone());

            preview_btn = preview_btn
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    handler(
                        HtmlPreviewAction::Open {
                            key: open_key.clone(),
                            source: source.clone(),
                        },
                        window,
                        cx,
                    );
                });
        }

        header_actions = header_actions.child(preview_btn);
    }

    let mut header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .min_h(px(38.0))
        .px(px(12.0))
        .py(px(6.0))
        .bg(theme.bg_panel)
        .child(header_left)
        .child(header_actions);

    if is_open {
        header = header.border_b_1().border_color(theme.border_subtle);
    }

    let card_debug = toggle_key.clone();

    let mut card = div()
        .id(SharedString::from(format!("{toggle_key}-card")))
        .debug_selector(move || format!("html-render-card:{card_debug}"))
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(10.0))
        .border_1()
        .border_color(theme.border_subtle)
        .bg(theme.bg_canvas)
        .overflow_hidden()
        .child(header);

    if is_open {
        let fallback_height =
            cached_height.unwrap_or_else(|| clamp_html_render_height(render.height)) as f32;

        let retry_source = HtmlFrameSource::ToolRender(render.clone());

        card = card.child(render_html_preview_body(
            &toggle_key,
            snapshot,
            fallback_height,
            retry_source,
            on_action,
            theme,
            cx,
        ));
    }

    card.into_any_element()
}

/// Renders the active preview body (Loading spinner, live `NativeView`, Unavailable notice, or
/// Error banner with retry) shared by both MCP `html_render` cards and Markdown ```` ```html ````
/// code blocks.
pub fn render_html_preview_body(
    toggle_key: &SharedString,
    snapshot: Option<HtmlFrameSnapshot>,
    fallback_height_px: f32,
    retry_source: HtmlFrameSource,
    on_action: Option<&HtmlPreviewActionHandler>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let height_px = snapshot
        .as_ref()
        .map_or(fallback_height_px, |s| s.height_px);

    match snapshot.map(|s| s.phase) {
        Some(HtmlFramePhase::Ready(native_view)) => div()
            .w_full()
            .h(px(height_px))
            .bg(theme.bg_canvas)
            .overflow_hidden()
            .child(native_view)
            .into_any_element(),
        Some(HtmlFramePhase::Unavailable(detail)) => div()
            .flex()
            .items_start()
            .gap(px(10.0))
            .w_full()
            .px(px(14.0))
            .py(px(14.0))
            .bg(theme.bg_canvas)
            .child(
                div()
                    .pt(px(1.0))
                    .flex_shrink_0()
                    .child(Icon::new(IconName::Info).size(px(15.0)).color(theme.accent)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "html_preview.unavailable_title")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(detail),
                    ),
            )
            .into_any_element(),
        Some(HtmlFramePhase::Failed(detail)) => {
            let hover_bg = theme.bg_control_hover;
            let retry_id = SharedString::from(format!("{toggle_key}-retry"));

            let mut retry_btn = div()
                .id(retry_id)
                .flex()
                .items_center()
                .gap(px(4.0))
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .bg(theme.bg_control)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_primary)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .child(
                    Icon::new(IconName::RotateCcw)
                        .size(px(12.0))
                        .color(theme.fg_muted),
                )
                .child(tr!(cx, "html_preview.retry"));

            if let Some(handler) = on_action.cloned() {
                let open_key = toggle_key.clone();

                retry_btn = retry_btn
                    .on_mouse_down(MouseButton::Left, |_, window, cx| {
                        window.prevent_default();
                        cx.stop_propagation();
                    })
                    .on_click(move |_event: &ClickEvent, window, cx| {
                        cx.stop_propagation();

                        handler(
                            HtmlPreviewAction::Open {
                                key: open_key.clone(),
                                source: retry_source.clone(),
                            },
                            window,
                            cx,
                        );
                    });
            }

            div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(10.0))
                .w_full()
                .px(px(14.0))
                .py(px(14.0))
                .bg(theme.bg_canvas)
                .child(
                    div()
                        .flex()
                        .items_start()
                        .gap(px(10.0))
                        .min_w_0()
                        .flex_1()
                        .child(
                            div().pt(px(1.0)).flex_shrink_0().child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(15.0))
                                    .color(theme.warn),
                            ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_primary)
                                        .child(tr!(cx, "html_preview.failed_title")),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.fg_muted)
                                        .child(detail),
                                ),
                        ),
                )
                .child(retry_btn)
                .into_any_element()
        }
        None | Some(HtmlFramePhase::Loading) => div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .w_full()
            .h(px(height_px.clamp(120.0, 260.0)))
            .bg(theme.bg_canvas)
            .text_size(px(12.0))
            .text_color(theme.fg_muted)
            .child(Spinner::new().size(px(14.0)).color(theme.accent))
            .child(tr!(cx, "html_preview.loading"))
            .into_any_element(),
    }
}
