use gpui::{
    Context, Entity, FontWeight, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmt_ui::{ActiveLocale, ActiveTheme, Icon, IconName, Theme, UiLocale};

use super::{MainViewState, PreviewSection};

struct NavItem {
    id: &'static str,
    icon: IconName,
    label: &'static str,
    meta: Option<&'static str>,
    section: PreviewSection,
}

pub(crate) struct SidebarPane {
    state: Entity<MainViewState>,
    _subscriptions: Vec<Subscription>,
}

impl SidebarPane {
    pub fn new(state: Entity<MainViewState>, cx: &mut Context<Self>) -> Self {
        let state_sub = cx.observe(&state, |_this, _state, cx| cx.notify());
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            state,
            _subscriptions: vec![state_sub, theme_sub, locale_sub],
        }
    }

    fn render_nav_row(
        &self,
        item: NavItem,
        active: PreviewSection,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let is_selected = item.section == active;

        let bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_frame
        };

        let hover_bg = theme.bg_control_hover;

        let fg = if is_selected {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let state = self.state.clone();
        let target_section = item.section;

        let mut row = div()
            .id(item.id)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(8.0))
            .bg(bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_click(move |_event, _window, cx| {
                state.update(cx, |state, cx| {
                    state.active_section = target_section;

                    cx.notify();
                });
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w_0()
                    .child(Icon::new(item.icon).size(px(15.0)).color(fg))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(if is_selected {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(fg)
                            .child(item.label),
                    ),
            );

        if let Some(meta_text) = item.meta {
            row = row.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(meta_text),
            );
        }

        row
    }
}

impl Render for SidebarPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let strings = cx.strings();
        let active = self.state.read(cx).active_section;
        let state_for_new = self.state.clone();
        let hover_bg = theme.bg_control_hover;

        div()
            .flex()
            .flex_col()
            .justify_between()
            .size_full()
            .px(px(10.0))
            .pb(px(10.0))
            .bg(theme.bg_frame)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .child(
                        div()
                            .id("sidebar-new-chat")
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .w_full()
                            .px(px(10.0))
                            .py(px(7.0))
                            .rounded(px(8.0))
                            .bg(theme.bg_control)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg))
                            .on_click(move |_event, _window, cx| {
                                state_for_new.update(cx, |state, cx| {
                                    state.active_section = PreviewSection::Gallery;

                                    cx.notify();
                                });
                            })
                            .child(
                                Icon::new(IconName::Plus)
                                    .size(px(15.0))
                                    .color(theme.fg_primary),
                            )
                            .child(strings.new_chat),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.fg_muted)
                                    .child("NiumaTerm"),
                            )
                            .child(self.render_nav_row(
                                NavItem {
                                    id: "nav-gallery",
                                    icon: IconName::Palette,
                                    label: strings.gallery,
                                    meta: Some("now"),
                                    section: PreviewSection::Gallery,
                                },
                                active,
                                cx,
                            ))
                            .child(self.render_nav_row(
                                NavItem {
                                    id: "nav-baseline",
                                    icon: IconName::Cpu,
                                    label: strings.baseline,
                                    meta: None,
                                    section: PreviewSection::Baseline,
                                },
                                active,
                                cx,
                            )),
                    ),
            )
            .child(self.render_nav_row(
                NavItem {
                    id: "nav-settings",
                    icon: IconName::Settings,
                    label: strings.settings,
                    meta: None,
                    section: PreviewSection::Settings,
                },
                active,
                cx,
            ))
    }
}
