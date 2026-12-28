//! Floating top-left shell navigation cluster (sidebar toggle, history back/forward, quick search).

use gpui::{
    Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use nmd_i18n::tr;
use nmd_ui::{Disableable, IconButton, IconName, UiSize};

use crate::app_state::AppState;
use crate::shortcuts::{
    ACTION_NAV_BACK, ACTION_NAV_FORWARD, ACTION_NAV_QUICK_SEARCH, ACTION_NAV_TOGGLE_SIDEBAR,
    tooltip_for_action,
};
use crate::views::ShellOverlayState;
use crate::views::view_helpers::observe_theme_locale;
use crate::window::MACOS_TITLEBAR_LEFT_INSET;

/// Floating top-left navigation cluster pinned over the left sidebar's titlebar spacer
/// (or the main header's animated left inset when the left sidebar is collapsed).
pub(crate) struct TopbarLeftCluster {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    can_go_back: bool,
    can_go_forward: bool,
    last_data_revision: u64,
    #[cfg(target_os = "macos")]
    is_fullscreen: bool,
    _subscriptions: Vec<Subscription>,
}

impl TopbarLeftCluster {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (can_go_back, can_go_forward, last_data_revision) = {
            let s = store.read(cx);
            let slice = s.topbar_slice();
            (slice.can_go_back, slice.can_go_forward, s.data_revision())
        };

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let data_rev = s.data_revision();

            if data_rev == this.last_data_revision {
                return;
            }

            this.last_data_revision = data_rev;
            let slice = s.topbar_slice();

            if this.can_go_back != slice.can_go_back || this.can_go_forward != slice.can_go_forward
            {
                this.can_go_back = slice.can_go_back;
                this.can_go_forward = slice.can_go_forward;
                cx.notify();
            }
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut subscriptions = vec![store_sub, theme_sub, locale_sub];
        #[cfg(not(target_os = "macos"))]
        let _ = window;

        #[cfg(target_os = "macos")]
        let is_fullscreen = {
            let is_fullscreen = window.is_fullscreen();

            let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
                let next_fullscreen = window.is_fullscreen();
                if this.is_fullscreen != next_fullscreen {
                    this.is_fullscreen = next_fullscreen;
                    cx.notify();
                }
            });
            subscriptions.push(bounds_sub);

            is_fullscreen
        };

        Self {
            store,
            overlays,
            can_go_back,
            can_go_forward,
            last_data_revision,
            #[cfg(target_os = "macos")]
            is_fullscreen,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for TopbarLeftCluster {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_macos_traffic_lights = cfg!(target_os = "macos") && !window.is_fullscreen();

        let left_inset = if show_macos_traffic_lights {
            px(MACOS_TITLEBAR_LEFT_INSET + 6.0)
        } else {
            px(12.0)
        };

        let store_sidebar = self.store.clone();
        let store_back = self.store.clone();
        let store_forward = self.store.clone();
        let overlays_search = self.overlays.clone();

        div()
            .debug_selector(|| "topbar-left-cluster".to_string())
            .flex()
            .items_center()
            .h_full()
            .pl(left_inset)
            .pr(px(8.0))
            .child(
                // Stop left mouse-down propagation on toolbar clusters so Windows HTCAPTION
                // dragging does not swallow button clicks inside the drag region.
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        IconButton::new("topbar-toggle-sidebar", IconName::PanelLeft)
                            .size(UiSize::Sm)
                            .ghost()
                            .tooltip(tooltip_for_action(
                                tr!(cx, "nav.toggle_sidebar"),
                                ACTION_NAV_TOGGLE_SIDEBAR,
                            ))
                            .on_click(move |_event, _window, cx| {
                                store_sidebar.update(cx, |store, cx| {
                                    store.toggle_sidebar(cx);
                                });
                            }),
                    )
                    .child(
                        IconButton::new("topbar-nav-back", IconName::ArrowLeft)
                            .size(UiSize::Sm)
                            .ghost()
                            .disabled(!self.can_go_back)
                            .tooltip(tooltip_for_action(tr!(cx, "nav.back"), ACTION_NAV_BACK))
                            .on_click(move |_event, _window, cx| {
                                store_back.update(cx, |store, cx| {
                                    store.go_back(cx);
                                });
                            }),
                    )
                    .child(
                        IconButton::new("topbar-nav-forward", IconName::ArrowRight)
                            .size(UiSize::Sm)
                            .ghost()
                            .disabled(!self.can_go_forward)
                            .tooltip(tooltip_for_action(
                                tr!(cx, "nav.forward"),
                                ACTION_NAV_FORWARD,
                            ))
                            .on_click(move |_event, _window, cx| {
                                store_forward.update(cx, |store, cx| {
                                    store.go_forward(cx);
                                });
                            }),
                    )
                    .child(
                        IconButton::new("topbar-quick-search", IconName::Search)
                            .size(UiSize::Sm)
                            .ghost()
                            .tooltip(tooltip_for_action(
                                tr!(cx, "nav.quick_search"),
                                ACTION_NAV_QUICK_SEARCH,
                            ))
                            .on_click(move |_event, _window, cx| {
                                overlays_search.update(cx, |overlays, cx| {
                                    overlays.open_quick_search(cx);
                                });
                            }),
                    ),
            )
    }
}
