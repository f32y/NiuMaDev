//! Shared composer primary action button (Send/Stop) and composer card container shell.

use gpui::{
    AnyElement, App, ClickEvent, ExternalPaths, Hsla, InteractiveElement, IntoElement, MouseButton,
    ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_ui::{
    ActiveTheme, Disableable, Icon, IconName, StyledExt, SurfaceRim, UiSize, h_flex, tooltip_text,
    v_flex,
};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DropPathsHandler = Box<dyn Fn(&ExternalPaths, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ComposerActionKind {
    Send,
    Stop,
}

/// Circular primary composer CTA shared by the main composer (`UiSize::Md`, 32px) and the side-chat
/// composer (`UiSize::Sm`, 28px).
///
/// Disabled buttons omit their click handler so clicks cannot trigger submission or cancellation.
#[derive(IntoElement)]
pub struct ComposerActionButton {
    id: SharedString,
    debug_selector: Option<SharedString>,
    kind: ComposerActionKind,
    size: UiSize,
    icon: Option<IconName>,
    tooltip: Option<SharedString>,
    disabled: bool,
    stop_mouse_down_propagation: bool,
    on_click: Option<ClickHandler>,
}

impl ComposerActionButton {
    pub fn send(id: impl Into<SharedString>) -> Self {
        Self::with_kind(id, ComposerActionKind::Send)
    }

    pub fn stop(id: impl Into<SharedString>) -> Self {
        Self::with_kind(id, ComposerActionKind::Stop)
    }

    fn with_kind(id: impl Into<SharedString>, kind: ComposerActionKind) -> Self {
        Self {
            id: id.into(),
            debug_selector: None,
            kind,
            size: UiSize::Md,
            icon: None,
            tooltip: None,
            disabled: false,
            stop_mouse_down_propagation: false,
            on_click: None,
        }
    }

    pub fn size(mut self, size: UiSize) -> Self {
        self.size = size;
        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    pub fn debug_selector(mut self, selector: impl Into<SharedString>) -> Self {
        self.debug_selector = Some(selector.into());
        self
    }

    pub fn stop_mouse_down_propagation(mut self) -> Self {
        self.stop_mouse_down_propagation = true;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl Disableable for ComposerActionButton {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for ComposerActionButton {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let selector = self.debug_selector.unwrap_or_else(|| self.id.clone());

        let (btn_size, send_icon_size, stop_icon_size) = match self.size {
            UiSize::Xxs | UiSize::Xs | UiSize::Sm => (px(28.0), px(14.0), px(11.0)),
            UiSize::Md | UiSize::Lg => (px(32.0), px(15.0), px(12.0)),
        };

        let mut btn = h_flex()
            .id(self.id)
            .debug_selector(move || selector.to_string())
            .justify_center()
            .flex_shrink_0()
            .size(btn_size)
            .rounded_full();

        if self.stop_mouse_down_propagation {
            btn = btn.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());
        } else {
            btn = btn.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default());
        }

        if let Some(tip) = self.tooltip {
            btn = btn.tooltip(tooltip_text(tip));
        }

        match self.kind {
            ComposerActionKind::Stop => {
                let is_dark = theme.is_dark();
                let stop_border = theme.danger.opacity(if is_dark { 0.28 } else { 0.22 });
                let stop_hover = theme.danger.opacity(if is_dark { 0.24 } else { 0.18 });
                let stop_hover_border = theme.danger.opacity(if is_dark { 0.38 } else { 0.32 });
                let stop_active = theme.danger.opacity(if is_dark { 0.32 } else { 0.25 });
                let icon = self.icon.unwrap_or(IconName::Square);

                btn = btn
                    .border_1()
                    .border_color(stop_border)
                    .bg(theme.danger_soft)
                    .child(Icon::new(icon).size(stop_icon_size).color(theme.danger));

                if self.disabled {
                    btn = btn.opacity(0.55);
                } else {
                    btn = btn
                        .cursor_pointer()
                        .hover(move |s| s.bg(stop_hover).border_color(stop_hover_border))
                        .active(move |s| s.bg(stop_active));

                    if let Some(handler) = self.on_click {
                        btn = btn.on_click(move |ev, window, cx| handler(ev, window, cx));
                    }
                }
            }
            ComposerActionKind::Send => {
                let (accent_hover, accent_active) = (theme.accent_hover, theme.accent);
                let icon = self.icon.unwrap_or(IconName::ArrowUp);

                btn = btn
                    .relative()
                    .bg(theme.accent)
                    .child(Icon::new(icon).size(send_icon_size).color(theme.accent_fg));

                if self.disabled {
                    btn = btn.opacity(0.35);
                } else {
                    let bevel_radius = btn_size * 0.5;

                    btn = btn
                        .shadow(theme.shadow_primary_cta.clone())
                        .child(SurfaceRim::button_bevel(
                            bevel_radius,
                            theme.button_bevel_top,
                            theme.button_bevel_bottom,
                        ))
                        .cursor_pointer()
                        .hover(move |s| s.bg(accent_hover))
                        .active(move |s| s.bg(accent_active).opacity(0.85));

                    if let Some(handler) = self.on_click {
                        btn = btn.on_click(move |ev, window, cx| handler(ev, window, cx));
                    }
                }
            }
        }

        btn
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ComposerShellVariant {
    Elevated,
    Compact,
}

/// Shared composer card frame supporting elevated main-composer styling (with top-docked banner,
/// specular rim, and file drag-and-drop highlight) and compact inline side-chat styling.
#[derive(IntoElement)]
pub struct ComposerCardShell {
    variant: ComposerShellVariant,
    focused: bool,
    border_color: Option<Hsla>,
    debug_selector: Option<DebugSelectorFn>,
    top_banner: Option<AnyElement>,
    on_external_paths_drop: Option<DropPathsHandler>,
    children: Vec<AnyElement>,
}

impl ComposerCardShell {
    /// Creates an elevated 20px-radius composer card matching the main workspace composer.
    pub fn new() -> Self {
        Self {
            variant: ComposerShellVariant::Elevated,
            focused: false,
            border_color: None,
            debug_selector: None,
            top_banner: None,
            on_external_paths_drop: None,
            children: Vec::new(),
        }
    }

    /// Creates a compact 10px-radius inline composer row matching the side-chat composer.
    pub fn compact() -> Self {
        Self {
            variant: ComposerShellVariant::Compact,
            ..Self::new()
        }
    }

    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    pub fn border_color(mut self, color: Hsla) -> Self {
        self.border_color = Some(color);
        self
    }

    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    pub fn top_banner(mut self, banner: Option<AnyElement>) -> Self {
        self.top_banner = banner;
        self
    }

    pub fn on_external_paths_drop(
        mut self,
        handler: impl Fn(&ExternalPaths, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_external_paths_drop = Some(Box::new(handler));
        self
    }
}

impl Default for ComposerCardShell {
    fn default() -> Self {
        Self::new()
    }
}

impl ParentElement for ComposerCardShell {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements);
    }
}

impl RenderOnce for ComposerCardShell {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let border_color = self.border_color.unwrap_or(if self.focused {
            theme.border_strong
        } else {
            theme.border_subtle
        });

        let mut shell = match self.variant {
            ComposerShellVariant::Elevated => {
                let card_specular = if self.focused {
                    theme.surface_specular_top_focus
                } else {
                    theme.surface_specular_top
                };

                v_flex()
                    .relative()
                    .w_full()
                    .surface(20.0, border_color, theme.elevated_surface())
                    .shadow(theme.shadow_elevated_input.clone())
                    .child(SurfaceRim::specular_top(px(20.0), card_specular))
            }
            ComposerShellVariant::Compact => div()
                .flex()
                .items_end()
                .gap(px(6.0))
                .pl(px(8.0))
                .pr(px(6.0))
                .py(px(6.0))
                .surface(10.0, border_color, theme.bg_panel),
        };

        if let Some(selector) = self.debug_selector {
            shell = shell.debug_selector(selector);
        }

        if let Some(on_drop) = self.on_external_paths_drop {
            let (drop_border, drop_bg) = (theme.accent, theme.accent_soft);

            shell = shell
                .drag_over::<ExternalPaths>(move |style, _, _, _| {
                    style.border_color(drop_border).bg(drop_bg)
                })
                .on_drop(move |paths: &ExternalPaths, window, cx| on_drop(paths, window, cx));
        }

        if let Some(banner) = self.top_banner {
            shell = shell.child(banner);
        }

        shell.children(self.children)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, IntoElement, Modifiers, MouseButton, ParentElement, Render, Styled,
        TestAppContext, Window, WindowAppearance, px, size,
    };
    use nmd_ui::{Banner, Disableable, UiSize, UiTone, v_flex};

    use super::{ComposerActionButton, ComposerCardShell};

    #[gpui::test]
    fn composer_action_button_blocks_disabled_clicks_and_card_shells_render(
        cx: &mut TestAppContext,
    ) {
        struct Harness {
            send_clicks: usize,
            stop_clicks: usize,
            disabled_send_clicks: usize,
            disabled_stop_clicks: usize,
        }

        impl Render for Harness {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let elevated = ComposerCardShell::new()
                    .focused(true)
                    .debug_selector(|| "test-elevated-shell".to_string())
                    .top_banner(Some(
                        Banner::new(UiTone::Warn, "Cache expired")
                            .rounded_top(px(19.0))
                            .debug_selector(|| "test-shell-banner".to_string())
                            .into_any_element(),
                    ))
                    .child(
                        ComposerActionButton::send("test-send-enabled")
                            .size(UiSize::Md)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.send_clicks += 1;
                                cx.notify();
                            })),
                    )
                    .child(
                        ComposerActionButton::send("test-send-disabled")
                            .size(UiSize::Md)
                            .disabled(true)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.disabled_send_clicks += 1;
                                cx.notify();
                            })),
                    );

                let compact = ComposerCardShell::compact()
                    .focused(false)
                    .debug_selector(|| "test-compact-shell".to_string())
                    .child(
                        ComposerActionButton::stop("test-stop-enabled")
                            .size(UiSize::Sm)
                            .stop_mouse_down_propagation()
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.stop_clicks += 1;
                                cx.notify();
                            })),
                    )
                    .child(
                        ComposerActionButton::stop("test-stop-disabled")
                            .size(UiSize::Sm)
                            .disabled(true)
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                this.disabled_stop_clicks += 1;
                                cx.notify();
                            })),
                    );

                v_flex()
                    .size_full()
                    .gap(px(8.0))
                    .child(elevated)
                    .child(compact)
            }
        }

        cx.update(|cx| nmd_ui::init(cx, WindowAppearance::Light));

        let (window, visual_cx) = cx.add_window_view(|_window, _cx| Harness {
            send_clicks: 0,
            stop_clicks: 0,
            disabled_send_clicks: 0,
            disabled_stop_clicks: 0,
        });

        visual_cx.update(|window, cx| {
            window.resize(size(px(480.0), px(360.0)));
            let _ = cx;
        });
        visual_cx.refresh().expect("refresh");

        let click = |vcx: &mut gpui::VisualTestContext, selector: &'static str| {
            let center = vcx.debug_bounds(selector).expect(selector).center();
            vcx.simulate_mouse_down(center, MouseButton::Left, Modifiers::default());
            vcx.simulate_mouse_up(center, MouseButton::Left, Modifiers::default());
            vcx.refresh().expect("refresh after click");
        };

        assert!(visual_cx.debug_bounds("test-elevated-shell").is_some());
        assert!(visual_cx.debug_bounds("test-shell-banner").is_some());
        assert!(visual_cx.debug_bounds("test-compact-shell").is_some());

        click(visual_cx, "test-send-enabled");
        click(visual_cx, "test-send-disabled");
        click(visual_cx, "test-stop-enabled");
        click(visual_cx, "test-stop-disabled");

        let counts = window.read_with(visual_cx, |h, _| {
            (
                h.send_clicks,
                h.disabled_send_clicks,
                h.stop_clicks,
                h.disabled_stop_clicks,
            )
        });
        assert_eq!(counts, (1, 0, 1, 0));
    }
}
