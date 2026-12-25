use std::rc::Rc;

use gpui::{
    AnyElement, App, FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, OperatingSystem, ParentElement, Pixels, RenderOnce, SharedString, Styled, Window,
    deferred, div, px,
};

use crate::assets::IconName;
use crate::button::{Button, IconButton};
use crate::checkbox::Checkbox;
use crate::icon::Icon;
use crate::overlay_host::{OVERLAY_PRIORITY_CONFIRM, OVERLAY_PRIORITY_DIALOG};
use crate::overlay_transition::{
    OverlayMotion, overlay_backdrop_transition, overlay_surface_transition,
};
use crate::styled_ext::UiSize;
use crate::theme::ActiveTheme;

type CloseHandler = Rc<dyn Fn(&mut Window, &mut App)>;

type EscapeHandler = Rc<dyn Fn(&mut Window, &mut App) -> bool>;

type CheckboxHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

/// Semantic emphasis for [`ConfirmDialog`] headers, icons, and keyboard default actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ConfirmTone {
    #[default]
    Neutral,
    Warning,
    Danger,
}

/// Platform-ordered modal action footer pairing a secondary/cancel action with a primary action.
///
/// Places the primary action on the left on Windows and on the right on macOS/Linux.
#[derive(IntoElement)]
pub struct ModalFooter {
    secondary: AnyElement,
    primary: AnyElement,
}

impl ModalFooter {
    pub fn new(secondary: impl IntoElement, primary: impl IntoElement) -> Self {
        Self {
            secondary: secondary.into_any_element(),
            primary: primary.into_any_element(),
        }
    }
}

impl RenderOnce for ModalFooter {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let is_windows = cx.platform_info().os == OperatingSystem::Windows;
        let row = div().flex().items_center().gap(px(8.0));

        if is_windows {
            row.child(self.primary).child(self.secondary)
        } else {
            row.child(self.secondary).child(self.primary)
        }
    }
}

/// Centered Antigravity-style modal dialog rendered in a deferred full-window overlay layer.
#[derive(IntoElement)]
pub struct ModalDialog {
    id: SharedString,
    title: Option<SharedString>,
    subtitle: Option<SharedString>,
    header_icon: Option<AnyElement>,
    width: Pixels,
    height: Option<Pixels>,
    max_height: Option<Pixels>,
    backdrop_padding: Pixels,
    bleed_body: bool,
    show_close_button: bool,
    dismiss_on_backdrop: bool,
    open: bool,
    priority: usize,
    focus_handle: Option<FocusHandle>,
    body: Option<AnyElement>,
    footer: Option<AnyElement>,
    on_close: Option<CloseHandler>,
    on_escape: Option<EscapeHandler>,
    on_enter: Option<CloseHandler>,
}

impl ModalDialog {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self::new_inner(id.into())
    }

    #[inline(never)]
    fn new_inner(id: SharedString) -> Self {
        Self {
            id,
            title: None,
            subtitle: None,
            header_icon: None,
            width: px(520.0),
            height: None,
            max_height: None,
            backdrop_padding: px(24.0),
            bleed_body: false,
            show_close_button: true,
            dismiss_on_backdrop: true,
            open: true,
            priority: OVERLAY_PRIORITY_DIALOG,
            focus_handle: None,
            body: None,
            footer: None,
            on_close: None,
            on_escape: None,
            on_enter: None,
        }
    }

    pub fn title(self, title: impl Into<SharedString>) -> Self {
        self.title_inner(title.into())
    }

    #[inline(never)]
    fn title_inner(mut self, title: SharedString) -> Self {
        self.title = Some(title);
        self
    }

    pub fn subtitle(self, subtitle: impl Into<SharedString>) -> Self {
        self.subtitle_inner(subtitle.into())
    }

    #[inline(never)]
    fn subtitle_inner(mut self, subtitle: SharedString) -> Self {
        self.subtitle = Some(subtitle);
        self
    }

    pub fn header_icon(self, icon: impl IntoElement) -> Self {
        self.header_icon_inner(icon.into_any_element())
    }

    #[inline(never)]
    fn header_icon_inner(mut self, icon: AnyElement) -> Self {
        self.header_icon = Some(icon);
        self
    }

    pub fn width(mut self, width: Pixels) -> Self {
        self.width = width;
        self
    }

    pub fn height(mut self, height: Pixels) -> Self {
        self.height = Some(height);
        self
    }

    pub fn max_height(mut self, max_height: Pixels) -> Self {
        self.max_height = Some(max_height);
        self
    }

    pub fn backdrop_padding(mut self, padding: Pixels) -> Self {
        self.backdrop_padding = padding;
        self
    }

    /// Renders the body edge-to-edge without default inner padding (for split/master-detail modals).
    pub fn bleed_body(mut self) -> Self {
        self.bleed_body = true;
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

    pub fn focus_handle(mut self, handle: FocusHandle) -> Self {
        self.focus_handle = Some(handle);
        self
    }

    pub fn body(self, body: impl IntoElement) -> Self {
        self.body_inner(body.into_any_element())
    }

    #[inline(never)]
    fn body_inner(mut self, body: AnyElement) -> Self {
        self.body = Some(body);
        self
    }

    pub fn footer(self, footer: impl IntoElement) -> Self {
        self.footer_inner(footer.into_any_element())
    }

    #[inline(never)]
    fn footer_inner(mut self, footer: AnyElement) -> Self {
        self.footer = Some(footer);
        self
    }

    pub fn on_close(self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close_rc(Rc::new(handler))
    }

    #[inline(never)]
    fn on_close_rc(mut self, handler: CloseHandler) -> Self {
        self.on_close = Some(handler);
        self
    }

    /// Intercepts Escape before `on_close`. Return `true` if a nested submodal consumed the key.
    pub fn on_escape(self, handler: impl Fn(&mut Window, &mut App) -> bool + 'static) -> Self {
        self.on_escape_rc(Rc::new(handler))
    }

    #[inline(never)]
    fn on_escape_rc(mut self, handler: EscapeHandler) -> Self {
        self.on_escape = Some(handler);
        self
    }

    pub fn on_enter(self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_enter_rc(Rc::new(handler))
    }

    #[inline(never)]
    fn on_enter_rc(mut self, handler: CloseHandler) -> Self {
        self.on_enter = Some(handler);
        self
    }
}

impl RenderOnce for ModalDialog {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let on_close_backdrop = self.on_close.as_ref().map(Rc::clone);
        let on_close_btn = self.on_close.as_ref().map(Rc::clone);
        let on_close_key = self.on_close.as_ref().map(Rc::clone);
        let on_escape_key = self.on_escape.as_ref().map(Rc::clone);
        let on_enter_key = self.on_enter.as_ref().map(Rc::clone);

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

        if let Some(h) = self.height {
            card = card.h(h).max_h_full();
        }
        if let Some(max_h) = self.max_height {
            card = card.max_h(max_h);
        }

        if self.title.is_some()
            || self.subtitle.is_some()
            || self.header_icon.is_some()
            || self.show_close_button
        {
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

            let mut title_cluster = div().flex().items_start().gap(px(12.0)).flex_1().min_w_0();

            if let Some(icon) = self.header_icon {
                title_cluster = title_cluster.child(icon);
            }

            title_cluster = title_cluster.child(title_col);

            let mut header = div()
                .flex()
                .items_start()
                .justify_between()
                .gap(px(12.0))
                .px(px(24.0))
                .pt(px(22.0))
                .pb(px(12.0))
                .child(title_cluster);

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
            let mut body_wrap = div().flex().flex_col().flex_1().min_h_0().w_full();
            if !self.bleed_body {
                body_wrap = body_wrap.px(px(24.0)).pb(px(20.0));
            }
            card = card.child(body_wrap.child(body));
        }

        if let Some(footer) = self.footer {
            card = card.child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .px(px(24.0))
                    .py(px(16.0))
                    .bg(theme.bg_panel)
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
            .p(self.backdrop_padding)
            .child(animated_card);

        if let Some(handle) = self.focus_handle {
            backdrop = backdrop.track_focus(&handle);
        }

        if self.open {
            backdrop = backdrop
                .occlude()
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        if let Some(on_escape) = &on_escape_key {
                            cx.stop_propagation();

                            if on_escape(window, cx) {
                                return;
                            }
                            if let Some(close) = &on_close_key {
                                close(window, cx);
                            }
                        } else if let Some(close) = &on_close_key {
                            cx.stop_propagation();
                            close(window, cx);
                        }
                    } else if event.keystroke.key == "enter"
                        && !event.keystroke.modifiers.shift
                        && !event.keystroke.modifiers.control
                        && !event.keystroke.modifiers.alt
                        && !event.keystroke.modifiers.platform
                        && let Some(enter) = &on_enter_key
                    {
                        cx.stop_propagation();
                        enter(window, cx);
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

struct ConfirmCheckbox {
    label: SharedString,
    checked: bool,
    on_toggle: CheckboxHandler,
}

/// Opinionated confirmation modal with semantic tones, optional checkbox, platform-native
/// action button ordering, and safe keyboard defaults.
#[derive(IntoElement)]
pub struct ConfirmDialog {
    id: SharedString,
    title: SharedString,
    message: SharedString,
    detail: Option<SharedString>,
    confirm_label: SharedString,
    cancel_label: SharedString,
    tone: ConfirmTone,
    icon: Option<IconName>,
    checkbox: Option<ConfirmCheckbox>,
    focus_handle: Option<FocusHandle>,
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
        Self::new_inner(id.into(), title.into(), message.into())
    }

    #[inline(never)]
    fn new_inner(id: SharedString, title: SharedString, message: SharedString) -> Self {
        Self {
            id,
            title,
            message,
            detail: None,
            confirm_label: SharedString::new_static("Confirm"),
            cancel_label: SharedString::new_static("Cancel"),
            tone: ConfirmTone::Neutral,
            icon: None,
            checkbox: None,
            focus_handle: None,
            open: true,
            on_confirm: None,
            on_cancel: None,
        }
    }

    pub fn detail(self, detail: impl Into<SharedString>) -> Self {
        self.detail_inner(detail.into())
    }

    #[inline(never)]
    fn detail_inner(mut self, value: SharedString) -> Self {
        if !value.trim().is_empty() {
            self.detail = Some(value);
        }
        self
    }

    pub fn confirm_label(self, label: impl Into<SharedString>) -> Self {
        self.confirm_label_inner(label.into())
    }

    #[inline(never)]
    fn confirm_label_inner(mut self, label: SharedString) -> Self {
        self.confirm_label = label;
        self
    }

    pub fn cancel_label(self, label: impl Into<SharedString>) -> Self {
        self.cancel_label_inner(label.into())
    }

    #[inline(never)]
    fn cancel_label_inner(mut self, label: SharedString) -> Self {
        self.cancel_label = label;
        self
    }

    pub fn tone(mut self, tone: ConfirmTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn destructive(mut self, destructive: bool) -> Self {
        self.tone = if destructive {
            ConfirmTone::Danger
        } else {
            ConfirmTone::Neutral
        };
        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn checkbox(
        self,
        label: impl Into<SharedString>,
        checked: bool,
        on_toggle: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.checkbox_inner(label.into(), checked, Rc::new(on_toggle))
    }

    #[inline(never)]
    fn checkbox_inner(
        mut self,
        label: SharedString,
        checked: bool,
        on_toggle: CheckboxHandler,
    ) -> Self {
        self.checkbox = Some(ConfirmCheckbox {
            label,
            checked,
            on_toggle,
        });
        self
    }

    pub fn focus_handle(mut self, handle: FocusHandle) -> Self {
        self.focus_handle = Some(handle);
        self
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    pub fn on_confirm(self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_confirm_rc(Rc::new(handler))
    }

    #[inline(never)]
    fn on_confirm_rc(mut self, handler: CloseHandler) -> Self {
        self.on_confirm = Some(handler);
        self
    }

    pub fn on_cancel(self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_cancel_rc(Rc::new(handler))
    }

    #[inline(never)]
    fn on_cancel_rc(mut self, handler: CloseHandler) -> Self {
        self.on_cancel = Some(handler);
        self
    }
}

impl RenderOnce for ConfirmDialog {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let on_cancel_btn = self.on_cancel.as_ref().map(Rc::clone);
        let on_cancel_modal = self.on_cancel.as_ref().map(Rc::clone);
        let on_confirm_btn = self.on_confirm.as_ref().map(Rc::clone);

        // Destructive dialogs default Enter to Cancel so pressing Enter cannot delete data by mistake.
        let on_enter_handler = match self.tone {
            ConfirmTone::Danger => self.on_cancel.as_ref().map(Rc::clone),
            ConfirmTone::Neutral | ConfirmTone::Warning => self.on_confirm.as_ref().map(Rc::clone),
        };

        let cancel_debug_id = self.id.clone();
        let confirm_debug_id = self.id.clone();
        let checkbox_debug_id = self.id.clone();
        let checkbox_el_id = (self.id.clone(), 12usize);
        let mut cancel_btn = Button::new((self.id.clone(), 10usize), self.cancel_label).secondary();

        if let Some(cancel) = on_cancel_btn {
            cancel_btn = cancel_btn.on_click(move |_event, window, cx| cancel(window, cx));
        }

        let mut confirm_btn = Button::new((self.id.clone(), 11usize), self.confirm_label);

        confirm_btn = match self.tone {
            ConfirmTone::Danger => confirm_btn.danger(),
            ConfirmTone::Warning => confirm_btn.warning(),
            ConfirmTone::Neutral => confirm_btn.primary(),
        };

        if let Some(confirm) = on_confirm_btn {
            confirm_btn = confirm_btn.on_click(move |_event, window, cx| confirm(window, cx));
        }

        let mut cancel_slot = div()
            .debug_selector(move || format!("confirm-cancel:{cancel_debug_id}"))
            .rounded_full()
            .child(cancel_btn);

        if self.tone == ConfirmTone::Danger {
            cancel_slot = cancel_slot
                .p(px(1.5))
                .border_1()
                .border_color(theme.accent_border);
        }

        let confirm_slot = div()
            .debug_selector(move || format!("confirm-ok:{confirm_debug_id}"))
            .child(confirm_btn);

        let mut body = div().flex().flex_col().gap(px(10.0)).child(
            div()
                .text_size(px(13.0))
                .line_height(px(19.0))
                .text_color(theme.fg_secondary)
                .child(self.message),
        );

        if let Some(detail) = self.detail {
            let (detail_border, detail_bg) = if self.tone == ConfirmTone::Warning {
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

            if self.tone == ConfirmTone::Warning {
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

        if let Some(checkbox) = self.checkbox {
            let on_toggle = checkbox.on_toggle;

            body = body.child(
                div()
                    .debug_selector(move || format!("confirm-checkbox:{checkbox_debug_id}"))
                    .pt(px(2.0))
                    .child(
                        Checkbox::new(checkbox_el_id, checkbox.checked)
                            .label(checkbox.label)
                            .on_toggle(move |checked, window, cx| on_toggle(checked, window, cx)),
                    ),
            );
        }

        let header_badge = match (self.tone, self.icon) {
            (ConfirmTone::Danger, icon) => Some((
                icon.unwrap_or(IconName::CircleAlert),
                theme.danger_soft,
                theme.danger,
            )),
            (ConfirmTone::Warning, icon) => Some((
                icon.unwrap_or(IconName::TriangleAlert),
                theme.warn_soft,
                theme.warn,
            )),
            (ConfirmTone::Neutral, Some(icon)) => Some((icon, theme.accent_soft, theme.accent)),
            (ConfirmTone::Neutral, None) => None,
        };

        let footer = ModalFooter::new(cancel_slot, confirm_slot);

        let tone_debug_id = self.id.clone();

        let mut modal = ModalDialog::new(self.id)
            .width(px(440.0))
            .open(self.open)
            .priority(OVERLAY_PRIORITY_CONFIRM)
            .title(self.title)
            .body(body)
            .footer(footer);

        if let Some((icon_name, bg, fg)) = header_badge {
            modal = modal.header_icon(
                div()
                    .debug_selector(move || format!("confirm-tone-icon:{tone_debug_id}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .size(px(32.0))
                    .rounded(px(9.0))
                    .bg(bg)
                    .child(Icon::new(icon_name).size(px(16.0)).color(fg)),
            );
        }

        if let Some(handle) = self.focus_handle {
            modal = modal.focus_handle(handle);
        }
        if let Some(cancel) = on_cancel_modal {
            modal = modal.on_close(move |window, cx| cancel(window, cx));
        }
        if let Some(enter) = on_enter_handler {
            modal = modal.on_enter(move |window, cx| enter(window, cx));
        }

        modal
    }
}
