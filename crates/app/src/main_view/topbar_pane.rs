use gpui::{
    Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, WindowControlArea, div, px,
};
use nmt_protocol::state::ResolvedLocale;
use nmt_ui::{
    ActiveLocale, ActiveTheme, Button, IconButton, IconName, Theme, UiLocale, UiSize, tooltip_text,
    tooltip_with_shortcut,
};

use super::{MainViewState, PreviewSection, SIDEBAR_WIDTH};
use crate::window::MACOS_TITLEBAR_LEFT_INSET;

pub(crate) struct TopbarPane {
    state: Entity<MainViewState>,
    _subscriptions: Vec<Subscription>,
}

impl TopbarPane {
    pub fn new(state: Entity<MainViewState>, cx: &mut Context<Self>) -> Self {
        let state_sub = cx.observe(&state, |_this, _state, cx| cx.notify());
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            state,
            _subscriptions: vec![state_sub, theme_sub, locale_sub],
        }
    }
}

impl Render for TopbarPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let strings = cx.strings();
        let locale = cx.ui_locale();
        let state = self.state.read(cx);
        let sidebar_open = state.sidebar_open;
        let is_dark = theme.is_dark();

        let section_title = match state.active_section {
            PreviewSection::Gallery => strings.gallery,
            PreviewSection::Settings => strings.settings,
            PreviewSection::Baseline => strings.baseline,
        };

        let left_inset = if cfg!(target_os = "macos") {
            px(MACOS_TITLEBAR_LEFT_INSET + 6.0)
        } else {
            px(12.0)
        };

        let locale_label = match locale {
            ResolvedLocale::En => "中文",
            ResolvedLocale::ZhCn => "EN",
        };

        let appearance_icon = if is_dark {
            IconName::Sun
        } else {
            IconName::Moon
        };

        let state_for_sidebar = self.state.clone();
        let state_for_theme = self.state.clone();
        let state_for_locale = self.state.clone();

        div()
            .flex()
            .items_center()
            .size_full()
            .bg(theme.bg_frame)
            .window_control_area(WindowControlArea::Drag)
            .child(
                div()
                    .w(px(SIDEBAR_WIDTH))
                    .pl(left_inset)
                    .pr(px(10.0))
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        IconButton::new("topbar-toggle-sidebar", IconName::PanelLeft)
                            .size(UiSize::Sm)
                            .ghost()
                            .tooltip(tooltip_with_shortcut("Toggle sidebar", "Cmd+B"))
                            .on_click(move |_event, _window, cx| {
                                state_for_sidebar.update(cx, |state, cx| {
                                    state.sidebar_open = !sidebar_open;

                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .pr(px(14.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .text_size(px(13.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child("NiumaTerm"),
                            )
                            .child(div().text_color(theme.fg_muted).child("/"))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_primary)
                                    .child(section_title),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Button::new("topbar-toggle-locale", locale_label)
                                    .size(UiSize::Sm)
                                    .soft()
                                    .pill()
                                    .on_click(move |_event, _window, cx| {
                                        state_for_locale.update(cx, |state, cx| {
                                            state.toggle_locale(cx);
                                        });
                                    }),
                            )
                            .child(
                                IconButton::new("topbar-toggle-theme", appearance_icon)
                                    .size(UiSize::Sm)
                                    .ghost()
                                    .tooltip(tooltip_text("Toggle appearance"))
                                    .on_click(move |_event, _window, cx| {
                                        state_for_theme.update(cx, |state, cx| {
                                            state.toggle_quick_appearance(cx);
                                        });
                                    }),
                            ),
                    ),
            )
    }
}
