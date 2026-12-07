use std::rc::Rc;

use gpui::{
    AnyElement, App, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    ParentElement, Pixels, RenderOnce, SharedString, Styled, Window, deferred, div, px,
};

use crate::assets::IconName;
use crate::button::{Button, IconButton};
use crate::icon::Icon;
use crate::overlay_host::{OVERLAY_PRIORITY_CONFIRM, OVERLAY_PRIORITY_DIALOG};
use crate::overlay_transition::{
    OverlayMotion, overlay_backdrop_transition, overlay_surface_transition,
};
use crate::styled_ext::UiSize;
use crate::theme::ActiveTheme;

type CloseHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Centered Antigravity-style modal dialog rendered in a deferred full-window overlay layer.
#[derive(IntoElement)]
pub struct ModalDialog {
    id: SharedString,
    title: Option<SharedString>,
    subtitle: Option<SharedString>,
    width: Pixels,
    max_height: Option<Pixels>,
    show_close_button: bool,
    dismiss_on_backdrop: bool,
    open: bool,
    priority: usize,
    body: Option<AnyElement>,
    footer: Option<AnyElement>,
    on_close: Option<CloseHandler>,
}

impl ModalDialog {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            title: None,
            subtitle: None,
            width: px(520.0),
            max_height: None,
            show_close_button: true,
            dismiss_on_backdrop: true,
            open: true,
            priority: OVERLAY_PRIORITY_DIALOG,
            body: None,
            footer: None,
            on_close: None,
        }
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());

        self
    }

    pub fn subtitle(mut self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle = Some(subtitle.into());

        self
    }

    pub fn width(mut self, width: Pixels) -> Self {
        self.width = width;

        self
    }

    pub fn max_height(mut self, max_height: Pixels) -> Self {
        self.max_height = Some(max_height);

        self
    }

    pub fn show_close_button(mut self, show: bool) -> Self {
        self.show_close_button = show;

        self
    }

    pub fn dismiss_on_backdrop(mut self, dismiss: bool) -> Self {
        self.dismiss_on_backdrop = dismiss;

        self
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;

        self
    }

    pub fn priority(mut self, priority: usize) -> Self {
        self.priority = priority;

        self
    }

    pub fn body(mut self, body: impl IntoElement) -> Self {
        self.body = Some(body.into_any_element());

        self
    }

    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());

        self
    }

    pub fn on_close(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(handler));

        self
    }
}

impl RenderOnce for ModalDialog {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let on_close_backdrop = self.on_close.as_ref().map(Rc::clone);
        let on_close_btn = self.on_close.as_ref().map(Rc::clone);
        let on_close_key = self.on_close.as_ref().map(Rc::clone);

        let debug_card_id = self.id.clone();

        let mut card = div()
            .id((self.id.clone(), 1usize))
            .debug_selector(move || format!("modal-card:{debug_card_id}"))
            .relative()
            .flex()
            .flex_col()
            .w(self.width)
            .max_w_full()
            .rounded(px(16.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.bg_panel)
            .shadow(theme.shadow_dialog.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                cx.stop_propagation();
            });

        if let Some(max_h) = self.max_height {
            card = card.max_h(max_h);
        }

        if self.title.is_some() || self.subtitle.is_some() || self.show_close_button {
            let mut title_col = div().flex().flex_col().gap(px(4.0)).flex_1().min_w_0();

            if let Some(title) = self.title {
                title_col = title_col.child(
                    div()
                        .text_size(px(17.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_primary)
                        .child(title),
                );
            }

            if let Some(subtitle) = self.subtitle {
                title_col = title_col.child(
                    div()
                        .text_size(px(13.0))
                        .text_color(theme.fg_muted)
                        .child(subtitle),
                );
            }

            let mut header = div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(12.0))
                .px(px(24.0))
                .pt(px(22.0))
                .pb(px(12.0))
                .child(title_col);

            if self.show_close_button {
                let mut close_btn = IconButton::new((self.id.clone(), 2usize), IconName::X)
                    .size(UiSize::Sm)
                    .outline()
                    .rounded_full();

                if let Some(close) = on_close_btn {
                    close_btn = close_btn.on_click(move |_event, window, cx| close(window, cx));
                }

                header = header.child(close_btn);
            }

            card = card.child(header);
        }

        if let Some(body) = self.body {
            card = card.child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(24.0))
                    .pb(px(20.0))
                    .child(body),
            );
        }

        if let Some(footer) = self.footer {
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .px(px(24.0))
                    .py(px(16.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(footer),
            );
        }

        let card_motion_id = (self.id.clone(), 100usize);
        let backdrop_motion_id = (self.id.clone(), 101usize);

        let animated_card =
            overlay_surface_transition(card_motion_id, self.open, OverlayMotion::dialog(), card);

        let mut backdrop = div()
            .id(self.id)
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(animated_card);

        if self.open {
            backdrop = backdrop
                .occlude()
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape"
                        && let Some(close) = &on_close_key
                    {
                        cx.stop_propagation();

                        close(window, cx);
                    }
                });

            if self.dismiss_on_backdrop
                && let Some(close) = on_close_backdrop
            {
                backdrop = backdrop.on_mouse_down(MouseButton::Left, move |_event, window, cx| {
                    cx.stop_propagation();

                    close(window, cx);
                });
            }
        }

        deferred(overlay_backdrop_transition(
            backdrop_motion_id,
            self.open,
            theme.backdrop_dialog,
            backdrop,
        ))
        .with_priority(self.priority)
    }
}

/// Opinionated confirmation modal with Cancel and Confirm capsule actions.
#[derive(IntoElement)]
pub struct ConfirmDialog {
    id: SharedString,
    title: SharedString,
    message: SharedString,
    detail: Option<SharedString>,
    confirm_label: SharedString,
    cancel_label: SharedString,
    warning: bool,
    destructive: bool,
    open: bool,
    on_confirm: Option<CloseHandler>,
    on_cancel: Option<CloseHandler>,
}

impl ConfirmDialog {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            message: message.into(),
            detail: None,
            confirm_label: SharedString::new_static("Confirm"),
            cancel_label: SharedString::new_static("Cancel"),
            warning: false,
            destructive: false,
            open: true,
            on_confirm: None,
            on_cancel: None,
        }
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        let value = detail.into();

        if !value.trim().is_empty() {
            self.detail = Some(value);
        }

        self
    }

    pub fn confirm_label(mut self, label: impl Into<SharedString>) -> Self {
        self.confirm_label = label.into();

        self
    }

    pub fn cancel_label(mut self, label: impl Into<SharedString>) -> Self {
        self.cancel_label = label.into();

        self
    }

    pub fn warning(mut self, warning: bool) -> Self {
        self.warning = warning;

        self
    }

    pub fn destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;

        self
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;

        self
    }

    pub fn on_confirm(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_confirm = Some(Rc::new(handler));

        self
    }

    pub fn on_cancel(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_cancel = Some(Rc::new(handler));

        self
    }
}

impl RenderOnce for ConfirmDialog {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let on_cancel_btn = self.on_cancel.as_ref().map(Rc::clone);
        let on_cancel_modal = self.on_cancel.as_ref().map(Rc::clone);
        let on_confirm = self.on_confirm.as_ref().map(Rc::clone);

        let cancel_debug_id = self.id.clone();
        let confirm_debug_id = self.id.clone();

        let mut cancel_btn = Button::new((self.id.clone(), 10usize), self.cancel_label).secondary();

        if let Some(cancel) = on_cancel_btn {
            cancel_btn = cancel_btn.on_click(move |_event, window, cx| cancel(window, cx));
        }

        let mut confirm_btn = Button::new((self.id.clone(), 11usize), self.confirm_label);

        confirm_btn = if self.destructive {
            confirm_btn.danger()
        } else if self.warning {
            confirm_btn.warning()
        } else {
            confirm_btn.primary()
        };

        if let Some(confirm) = on_confirm {
            confirm_btn = confirm_btn.on_click(move |_event, window, cx| confirm(window, cx));
        }

        let mut body = div().flex().flex_col().gap(px(10.0)).child(
            div()
                .text_size(px(13.0))
                .line_height(px(19.0))
                .text_color(theme.fg_secondary)
                .child(self.message),
        );

        if let Some(detail) = self.detail {
            let (detail_border, detail_bg) = if self.warning && !self.destructive {
                (theme.warn.opacity(0.30), theme.warn_soft)
            } else {
                (theme.border_subtle, theme.bg_control)
            };

            let mut detail_box = div()
                .flex()
                .items_start()
                .gap(px(8.0))
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(detail_border)
                .bg(detail_bg)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme.fg_primary);

            if self.warning && !self.destructive {
                detail_box = detail_box.child(
                    div().mt(px(1.5)).flex_shrink_0().child(
                        Icon::new(IconName::TriangleAlert)
                            .size(px(13.5))
                            .color(theme.warn),
                    ),
                );
            }

            body = body.child(detail_box.child(div().flex_1().min_w_0().child(detail)));
        }

        let mut modal = ModalDialog::new(self.id)
            .width(px(440.0))
            .open(self.open)
            .priority(OVERLAY_PRIORITY_CONFIRM)
            .title(self.title)
            .body(body)
            .footer(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .debug_selector(move || format!("confirm-cancel:{cancel_debug_id}"))
                            .child(cancel_btn),
                    )
                    .child(
                        div()
                            .debug_selector(move || format!("confirm-ok:{confirm_debug_id}"))
                            .child(confirm_btn),
                    ),
            );

        if let Some(cancel) = on_cancel_modal {
            modal = modal.on_close(move |window, cx| cancel(window, cx));
        }

        modal
    }
}
