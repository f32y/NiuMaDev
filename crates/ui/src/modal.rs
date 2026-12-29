use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ElementId, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, OperatingSystem, ParentElement, Pixels, RenderOnce, ScrollHandle,
    SharedString, Styled, Window, deferred, div, px,
};

use crate::assets::IconName;
use crate::button::{Button, ButtonVariant, IconButton};
use crate::checkbox::Checkbox;
use crate::icon::Icon;
use crate::menu_nav::is_unmodified_enter;
use crate::overlay_host::{
    EscapeAction, OVERLAY_PRIORITY_CONFIRM, OVERLAY_PRIORITY_DIALOG, OverlayAction,
};
use crate::overlay_transition::{
    OverlayMotion, overlay_backdrop_transition, overlay_surface_transition,
};
use crate::scroll_area::ScrollArea;
use crate::styled_ext::{StyledExt, UiSize, UiTone, h_between, h_stack, text_el, v_flex, v_stack};
use crate::theme::ActiveTheme;

type CheckboxHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

macro_rules! noinline_setters {
    ($($name:ident($arg:ty => $conv:expr) -> $inner:ident($ty:ty) |$this:ident, $v:ident| $body:expr;)*) => {
        $(
            pub fn $name(self, value: $arg) -> Self { self.$inner(($conv)(value)) }
            #[inline(never)]
            fn $inner(mut self, $v: $ty) -> Self { let $this = &mut self; $body; self }
        )*
    };
}

/// Semantic emphasis for [`ConfirmDialog`] headers, icons, and keyboard default actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ConfirmTone {
    #[default]
    Neutral,
    Warning,
    Danger,
}

impl ConfirmTone {
    pub const fn ui_tone(self) -> UiTone {
        match self {
            Self::Neutral => UiTone::Neutral,
            Self::Warning => UiTone::Warn,
            Self::Danger => UiTone::Danger,
        }
    }
}

impl From<ConfirmTone> for UiTone {
    fn from(tone: ConfirmTone) -> Self {
        tone.ui_tone()
    }
}

/// Platform-ordered modal action footer pairing a secondary/cancel action, an optional
/// middle action, and a primary action.
#[derive(IntoElement)]
pub struct ModalFooter {
    secondary: AnyElement,
    extra: Option<AnyElement>,
    primary: AnyElement,
}

impl ModalFooter {
    pub fn new(secondary: impl IntoElement, primary: impl IntoElement) -> Self {
        Self {
            secondary: secondary.into_any_element(),
            extra: None,
            primary: primary.into_any_element(),
        }
    }

    pub fn with_extra(
        secondary: impl IntoElement,
        extra: impl IntoElement,
        primary: impl IntoElement,
    ) -> Self {
        Self {
            secondary: secondary.into_any_element(),
            extra: Some(extra.into_any_element()),
            primary: primary.into_any_element(),
        }
    }
}

impl RenderOnce for ModalFooter {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut row = h_stack(8.0);

        if cx.platform_info().os == OperatingSystem::Windows {
            row = row.child(self.primary);

            if let Some(extra) = self.extra {
                row = row.child(extra);
            }

            row.child(self.secondary)
        } else {
            row = row.child(self.secondary);

            if let Some(extra) = self.extra {
                row = row.child(extra);
            }

            row.child(self.primary)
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
    scrollable_body: bool,
    body_scroll_handle: Option<ScrollHandle>,
    show_close_button: bool,
    dismiss_on_backdrop: bool,
    open: bool,
    priority: usize,
    focus_handle: Option<FocusHandle>,
    body: Option<AnyElement>,
    footer: Option<AnyElement>,
    on_close: Option<OverlayAction>,
    on_escape: Option<EscapeAction>,
    on_enter: Option<OverlayAction>,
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
            scrollable_body: false,
            body_scroll_handle: None,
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

    noinline_setters!(
        title(impl Into<SharedString> => Into::into) -> title_inner(SharedString) |this, v| this.title = Some(v);
        subtitle(impl Into<SharedString> => Into::into) -> subtitle_inner(SharedString) |this, v| this.subtitle = Some(v);
        header_icon(impl IntoElement => IntoElement::into_any_element) -> header_icon_inner(AnyElement) |this, v| this.header_icon = Some(v);
        body(impl IntoElement => IntoElement::into_any_element) -> body_inner(AnyElement) |this, v| this.body = Some(v);
        footer(impl IntoElement => IntoElement::into_any_element) -> footer_inner(AnyElement) |this, v| this.footer = Some(v);
        on_close(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_close_rc(OverlayAction) |this, v| this.on_close = Some(v);
        on_escape(impl Fn(&mut Window, &mut App) -> bool + 'static => Rc::new) -> on_escape_rc(EscapeAction) |this, v| this.on_escape = Some(v);
        on_enter(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_enter_rc(OverlayAction) |this, v| this.on_enter = Some(v);
    );

    define_setters!(@val
        width(Pixels) => width;
        backdrop_padding(Pixels) => backdrop_padding;
        show_close_button(bool) => show_close_button;
        dismiss_on_backdrop(bool) => dismiss_on_backdrop;
        open(bool) => open;
        priority(usize) => priority;
    );

    define_setters!(@opt
        height(Pixels) => height;
        max_height(Pixels) => max_height;
        focus_handle(FocusHandle) => focus_handle;
    );

    pub fn bleed_body(mut self) -> Self {
        self.bleed_body = true;
        self
    }

    /// Wraps the dialog body in a viewport-capped auto-hiding [`ScrollArea`] so tall forms
    /// scroll cleanly without overflowing the window while keeping header and footer pinned.
    pub fn scrollable_body(mut self) -> Self {
        self.scrollable_body = true;
        self
    }

    /// Enables [`Self::scrollable_body`] and binds an external `ScrollHandle` for programmatic
    /// scroll control or testing.
    pub fn body_scroll_handle(mut self, handle: ScrollHandle) -> Self {
        self.scrollable_body = true;
        self.body_scroll_handle = Some(handle);
        self
    }
}

impl RenderOnce for ModalDialog {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let debug_card_id = self.id.clone();
        let has_header = self.title.is_some()
            || self.subtitle.is_some()
            || self.header_icon.is_some()
            || self.show_close_button;
        let has_subtitle = self.subtitle.is_some();
        let has_footer = self.footer.is_some();

        let mut card = v_flex()
            .id((self.id.clone(), 1usize))
            .debug_selector(move || format!("modal-card:{debug_card_id}"))
            .relative()
            .w(self.width)
            .max_w_full()
            .max_h_full()
            .surface(16.0, theme.border_strong, theme.bg_panel)
            .shadow(theme.shadow_dialog.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .when_some(self.height, |c, h| c.h(h))
            .when_some(self.max_height, |c, max_h| c.max_h(max_h));

        if has_header {
            let title_col = v_stack(4.0)
                .flex_min_w_0()
                .when_some(self.title, |col, t| {
                    col.child(text_el(17.0, theme.fg_primary, t).font_weight(FontWeight::SEMIBOLD))
                })
                .when_some(self.subtitle, |col, s| {
                    col.child(text_el(13.0, theme.fg_muted, s))
                });

            let cluster = div()
                .flex()
                .items_start()
                .gap(px(12.0))
                .flex_min_w_0()
                .when_some(self.header_icon, |cl, icon| cl.child(icon))
                .child(title_col);

            let mut header = div()
                .flex()
                .flex_shrink_0()
                .items_start()
                .justify_between()
                .gap(px(12.0))
                .px(px(24.0))
                .pt(px(22.0))
                .pb(px(12.0))
                .child(cluster);

            if self.show_close_button {
                let mut btn = IconButton::new((self.id.clone(), 2usize), IconName::X)
                    .size(UiSize::Sm)
                    .outline()
                    .rounded_full();

                if let Some(close) = self.on_close.as_ref().map(Rc::clone) {
                    btn = btn.on_click(move |_, window, cx| close(window, cx));
                }

                header = header.child(btn);
            }

            card = card.child(header);
        }

        if let Some(body) = self.body {
            if self.scrollable_body {
                let viewport_card_max = (f32::from(window.viewport_size().height)
                    - f32::from(self.backdrop_padding) * 2.0)
                    .max(180.0);

                let card_cap = self
                    .height
                    .or(self.max_height)
                    .map_or(viewport_card_max, |limit| {
                        f32::from(limit).min(viewport_card_max)
                    });

                let chrome_reserve = if has_header {
                    if has_subtitle { 96.0 } else { 72.0 }
                } else {
                    0.0
                } + if has_footer { 68.0 } else { 0.0 };
                let max_body_h = px((card_cap - chrome_reserve).max(120.0));
                let scroll_debug_id = self.id.clone();

                let mut scroll = ScrollArea::bounded(
                    (ElementId::from(self.id.clone()), "body-scroll"),
                    max_body_h,
                )
                .debug_selector(move || format!("modal-body-scroll:{scroll_debug_id}"));

                if let Some(handle) = self.body_scroll_handle {
                    scroll = scroll.handle(handle);
                }
                if !self.bleed_body {
                    scroll = scroll.px(px(24.0)).pb(px(20.0));
                }

                card = card.child(scroll.child(body));
            } else {
                card = card.child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .when(!self.bleed_body, |w| w.px(px(24.0)).pb(px(20.0)))
                        .child(body),
                );
            }
        }

        if let Some(footer) = self.footer {
            card = card.child(
                h_stack(8.0)
                    .flex_shrink_0()
                    .justify_end()
                    .pad_xy(24.0, 16.0)
                    .bg(theme.bg_panel)
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(footer),
            );
        }

        let animated_card = overlay_surface_transition(
            (self.id.clone(), 100usize),
            self.open,
            OverlayMotion::dialog(),
            card,
        );

        let mut backdrop = div()
            .id(self.id.clone())
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(self.backdrop_padding)
            .child(animated_card)
            .when_some(self.focus_handle, |b, handle| b.track_focus(&handle));

        if self.open {
            let on_close_key = self.on_close.as_ref().map(Rc::clone);
            let (on_escape, on_enter) = (self.on_escape, self.on_enter);

            backdrop = backdrop
                .occlude()
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        let consumed = on_escape.as_ref().is_some_and(|f| {
                            cx.stop_propagation();
                            f(window, cx)
                        });

                        if !consumed && let Some(close) = &on_close_key {
                            cx.stop_propagation();
                            close(window, cx);
                        }
                    } else if is_unmodified_enter(event)
                        && let Some(enter) = &on_enter
                    {
                        cx.stop_propagation();
                        enter(window, cx);
                    }
                })
                .when_some(
                    self.dismiss_on_backdrop.then_some(self.on_close).flatten(),
                    |b, close| {
                        b.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            close(window, cx);
                        })
                    },
                );
        }

        deferred(overlay_backdrop_transition(
            (self.id, 101usize),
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

struct ConfirmExtraAction {
    label: SharedString,
    variant: ButtonVariant,
    debug_selector: Option<SharedString>,
    on_click: OverlayAction,
}

/// Opinionated confirmation modal with semantic tones, optional checkbox, custom body content,
/// optional third action, platform-native button ordering, and safe keyboard defaults.
#[derive(IntoElement)]
pub struct ConfirmDialog {
    id: SharedString,
    title: SharedString,
    message: SharedString,
    detail: Option<SharedString>,
    custom_body: Option<AnyElement>,
    confirm_label: SharedString,
    cancel_label: SharedString,
    extra_action: Option<ConfirmExtraAction>,
    width: Pixels,
    tone: ConfirmTone,
    icon: Option<IconName>,
    checkbox: Option<ConfirmCheckbox>,
    focus_handle: Option<FocusHandle>,
    open: bool,
    on_confirm: Option<OverlayAction>,
    on_cancel: Option<OverlayAction>,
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
            custom_body: None,
            confirm_label: SharedString::new_static("Confirm"),
            cancel_label: SharedString::new_static("Cancel"),
            extra_action: None,
            width: px(440.0),
            tone: ConfirmTone::Neutral,
            icon: None,
            checkbox: None,
            focus_handle: None,
            open: true,
            on_confirm: None,
            on_cancel: None,
        }
    }

    noinline_setters!(
        detail(impl Into<SharedString> => Into::into) -> detail_inner(SharedString) |this, v| {
            if !v.trim().is_empty() { this.detail = Some(v); }
        };
        confirm_label(impl Into<SharedString> => Into::into) -> confirm_label_inner(SharedString) |this, v| this.confirm_label = v;
        cancel_label(impl Into<SharedString> => Into::into) -> cancel_label_inner(SharedString) |this, v| this.cancel_label = v;
        on_confirm(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_confirm_rc(OverlayAction) |this, v| this.on_confirm = Some(v);
        on_cancel(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_cancel_rc(OverlayAction) |this, v| this.on_cancel = Some(v);
    );

    define_setters!(@val width(Pixels) => width; tone(ConfirmTone) => tone; open(bool) => open;);

    define_setters!(@opt icon(IconName) => icon; focus_handle(FocusHandle) => focus_handle;);

    pub fn custom_body(self, body: impl IntoElement) -> Self {
        self.custom_body_inner(body.into_any_element())
    }

    #[inline(never)]
    fn custom_body_inner(mut self, body: AnyElement) -> Self {
        self.custom_body = Some(body);
        self
    }

    pub fn extra_action(
        self,
        label: impl Into<SharedString>,
        variant: ButtonVariant,
        debug_selector: Option<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.extra_action_inner(label.into(), variant, debug_selector, Rc::new(on_click))
    }

    #[inline(never)]
    fn extra_action_inner(
        mut self,
        label: SharedString,
        variant: ButtonVariant,
        debug_selector: Option<SharedString>,
        on_click: OverlayAction,
    ) -> Self {
        self.extra_action = Some(ConfirmExtraAction {
            label,
            variant,
            debug_selector,
            on_click,
        });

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
}

impl RenderOnce for ConfirmDialog {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let on_cancel_modal = self.on_cancel.as_ref().map(Rc::clone);
        let base_confirm = Button::new((self.id.clone(), 11usize), self.confirm_label);

        // Destructive dialogs default Enter to Cancel so pressing Enter cannot delete data by mistake.
        let (on_enter_handler, mut confirm_btn, header_badge) = match self.tone {
            ConfirmTone::Danger => (
                self.on_cancel.as_ref().map(Rc::clone),
                base_confirm.danger(),
                Some((
                    self.icon.unwrap_or(IconName::CircleAlert),
                    theme.danger_soft,
                    theme.danger,
                )),
            ),
            ConfirmTone::Warning => (
                self.on_confirm.as_ref().map(Rc::clone),
                base_confirm.warning(),
                Some((
                    self.icon.unwrap_or(IconName::TriangleAlert),
                    theme.warn_soft,
                    theme.warn,
                )),
            ),
            ConfirmTone::Neutral => (
                self.on_confirm.as_ref().map(Rc::clone),
                base_confirm.primary(),
                self.icon.map(|i| (i, theme.accent_soft, theme.accent)),
            ),
        };

        let mut cancel_btn = Button::new((self.id.clone(), 10usize), self.cancel_label).secondary();

        if let Some(cancel) = self.on_cancel {
            cancel_btn = cancel_btn.on_click(move |_, window, cx| cancel(window, cx));
        }

        if let Some(confirm) = self.on_confirm {
            confirm_btn = confirm_btn.on_click(move |_, window, cx| confirm(window, cx));
        }

        let (cancel_id, confirm_id, cb_id, tone_id) = (
            self.id.clone(),
            self.id.clone(),
            self.id.clone(),
            self.id.clone(),
        );

        let cancel_slot = div()
            .debug_selector(move || format!("confirm-cancel:{cancel_id}"))
            .rounded_full()
            .when(self.tone == ConfirmTone::Danger, |s| {
                s.p(px(1.5)).border_1().border_color(theme.accent_border)
            })
            .child(cancel_btn);

        let confirm_slot = div()
            .debug_selector(move || format!("confirm-ok:{confirm_id}"))
            .child(confirm_btn);

        let mut body = v_stack(10.0)
            .child(text_el(13.0, theme.fg_secondary, self.message).line_height(px(19.0)));

        if let Some(detail) = self.detail {
            let is_warn = self.tone == ConfirmTone::Warning;

            let (border, bg) = if is_warn {
                (theme.warn.opacity(0.30), theme.warn_soft)
            } else {
                (theme.border_subtle, theme.bg_control)
            };

            body = body.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.0))
                    .w_full()
                    .pad_xy(10.0, 8.0)
                    .surface(8.0, border, bg)
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.fg_primary)
                    .when(is_warn, |d| {
                        d.child(
                            div().mt(px(1.5)).flex_shrink_0().child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(13.5))
                                    .color(theme.warn),
                            ),
                        )
                    })
                    .child(div().flex_min_w_0().child(detail)),
            );
        }

        if let Some(custom_body) = self.custom_body {
            body = body.child(custom_body);
        }

        if let Some(cb) = self.checkbox {
            let on_toggle = cb.on_toggle;

            body = body.child(
                div()
                    .debug_selector(move || format!("confirm-checkbox:{cb_id}"))
                    .pt(px(2.0))
                    .child(
                        Checkbox::new((self.id.clone(), 12usize), cb.checked)
                            .label(cb.label)
                            .on_toggle(move |checked, window, cx| on_toggle(checked, window, cx)),
                    ),
            );
        }

        let footer = if let Some(extra) = self.extra_action {
            let on_extra = extra.on_click;

            let mut extra_btn = Button::new((self.id.clone(), 13usize), extra.label)
                .variant(extra.variant)
                .on_click(move |_, window, cx| on_extra(window, cx));

            if let Some(sel) = extra.debug_selector {
                extra_btn = extra_btn.debug_selector(move || sel.to_string());
            }

            ModalFooter::with_extra(cancel_slot, extra_btn, confirm_slot)
        } else {
            ModalFooter::new(cancel_slot, confirm_slot)
        };

        let mut modal = ModalDialog::new(self.id)
            .width(self.width)
            .open(self.open)
            .priority(OVERLAY_PRIORITY_CONFIRM)
            .title(self.title)
            .body(body)
            .footer(footer);

        if let Some((icon_name, bg, fg)) = header_badge {
            modal = modal.header_icon(
                h_between()
                    .debug_selector(move || format!("confirm-tone-icon:{tone_id}"))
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
