//! Reusable thumbnail & file-reference chip strip rendered at the top of the composer card.

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, FontWeight, Image, InteractiveElement, IntoElement, MouseButton,
    ObjectFit, ParentElement, SharedString, StatefulInteractiveElement, Styled, StyledImage,
    Window, div, img, px,
};
use nmd_protocol::chat::{FileReference, FileReferenceKind};
use nmd_ui::{ActiveTheme, Icon, IconName, tooltip_text};

pub type AttachmentIndexFn = Rc<dyn Fn(usize, &mut Window, &mut App)>;

pub struct AttachmentThumbnailRef<'a> {
    pub label: &'a SharedString,
    pub preview: Option<&'a Arc<Image>>,
}

pub struct AttachmentStripHandlers {
    pub on_open_lightbox: AttachmentIndexFn,
    pub on_remove_attachment: AttachmentIndexFn,
    pub on_remove_reference: AttachmentIndexFn,
}

pub fn render_attachment_strip(
    attachments: &[AttachmentThumbnailRef<'_>],
    references: &[FileReference],
    handlers: AttachmentStripHandlers,
    cx: &App,
) -> Option<AnyElement> {
    if attachments.is_empty() && references.is_empty() {
        return None;
    }

    let theme = cx.theme();
    let hover_bg = theme.bg_control_hover;
    let hover_border = theme.border_strong;

    let mut strip = div()
        .debug_selector(|| "composer-attachment-strip".to_string())
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(8.0))
        .w_full()
        .px(px(14.0))
        .pt(px(12.0))
        .pb(px(2.0));

    for (idx, attachment) in attachments.iter().enumerate() {
        let thumb_label = attachment.label.clone();
        let on_open = Rc::clone(&handlers.on_open_lightbox);
        let on_remove = Rc::clone(&handlers.on_remove_attachment);

        strip = strip.child(
            div()
                .id(SharedString::from(format!("composer-att-thumb-{idx}")))
                .relative()
                .debug_selector(move || format!("composer-att-thumb:{idx}"))
                .size(px(48.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .overflow_hidden()
                .cursor_pointer()
                .hover(move |s| s.border_color(hover_border))
                .tooltip(tooltip_text(thumb_label))
                .on_click(move |_event: &ClickEvent, window, cx| {
                    cx.stop_propagation();

                    on_open(idx, window, cx);
                })
                .child(if let Some(preview) = attachment.preview {
                    img(Arc::clone(preview))
                        .size_full()
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size_full()
                        .child(
                            Icon::new(IconName::Image)
                                .size(px(18.0))
                                .color(theme.fg_muted),
                        )
                        .into_any_element()
                })
                .child(
                    div()
                        .id(SharedString::from(format!("composer-remove-att-{idx}")))
                        .debug_selector(move || format!("composer-remove-att:{idx}"))
                        .absolute()
                        .top(px(2.0))
                        .right(px(2.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(16.0))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_popover.opacity(0.9))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_event: &ClickEvent, window, cx| {
                            cx.stop_propagation();

                            on_remove(idx, window, cx);
                        })
                        .child(
                            Icon::new(IconName::X)
                                .size(px(10.0))
                                .color(theme.fg_primary),
                        ),
                ),
        );
    }

    for (idx, file_ref) in references.iter().enumerate() {
        let icon = match file_ref.kind {
            FileReferenceKind::Directory => IconName::Folder,
            FileReferenceKind::File => IconName::FileCode,
        };

        let full_path_tooltip = SharedString::from(file_ref.absolute_path.clone());
        let on_remove_ref = Rc::clone(&handlers.on_remove_reference);

        strip = strip.child(
            div()
                .id(SharedString::from(format!("composer-ref-chip-{idx}")))
                .debug_selector(move || format!("composer-ref-chip:{idx}"))
                .flex()
                .items_center()
                .gap(px(5.0))
                .max_w(px(240.0))
                .h(px(26.0))
                .pl(px(8.0))
                .pr(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .tooltip(tooltip_text(full_path_tooltip))
                .child(Icon::new(icon).size(px(12.0)).color(theme.fg_muted))
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_secondary)
                        .child(format!("@{}", file_ref.relative_path)),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("composer-remove-ref-{idx}")))
                        .debug_selector(move || format!("composer-remove-ref:{idx}"))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(16.0))
                        .rounded_full()
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(move |_event: &ClickEvent, window, cx| {
                            cx.stop_propagation();

                            on_remove_ref(idx, window, cx);
                        })
                        .child(Icon::new(IconName::X).size(px(10.5)).color(theme.fg_muted)),
                ),
        );
    }

    Some(strip.into_any_element())
}
