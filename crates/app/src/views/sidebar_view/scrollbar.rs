//! Standalone sibling `PaneSlot` view for the sidebar workspace list scrollbar.
//!
//! Mounted alongside `SidebarView` via `PaneSlot::overlay_right` so scroll-only 30 FPS
//! auto-hide fades and track hover never invalidate `SidebarView`'s `PaneSlot` cache.

use std::time::Duration;

use gpui::{
    Context, EntityId, InteractiveElement, IntoElement, ParentElement, Pixels, Render,
    ScrollHandle, Styled, Subscription, Window, div, px,
};
use nmd_ui::{SCROLLBAR_TRACK_WIDTH, Scrollbar, Theme};

const SIDEBAR_SCROLLBAR_AUTO_HIDE_DELAY: Duration = Duration::from_secs(1);
const SIDEBAR_SCROLLBAR_THUMB_EDGE_INSET: f32 = 1.0;

pub(crate) struct SidebarScrollbarView {
    scroll_handle: ScrollHandle,
    target_view: EntityId,
    viewport_top: Pixels,
    viewport_height: Pixels,
    _theme_sub: Subscription,
}

impl SidebarScrollbarView {
    pub(super) fn new(
        scroll_handle: ScrollHandle,
        target_view: EntityId,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.viewport_height > px(1.0) {
                cx.notify();
            }
        });

        Self {
            scroll_handle,
            target_view,
            viewport_top: px(0.0),
            viewport_height: px(0.0),
            _theme_sub: theme_sub,
        }
    }

    pub(super) fn sync_viewport(&mut self, top: Pixels, height: Pixels, cx: &mut Context<Self>) {
        self.viewport_top = top;
        self.viewport_height = height;

        cx.notify();
    }
}

impl Render for SidebarScrollbarView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if self.viewport_height <= px(1.0) {
            return div().relative().size_full();
        }

        div().relative().size_full().child(
            div()
                .absolute()
                .top(self.viewport_top)
                .right_0()
                .w(SCROLLBAR_TRACK_WIDTH)
                .h(self.viewport_height)
                .debug_selector(|| "sidebar-scrollbar-host".to_string())
                .child(
                    Scrollbar::vertical(self.scroll_handle.clone())
                        .id("sidebar-workspace-scrollbar")
                        .thumb_edge_inset(px(SIDEBAR_SCROLLBAR_THUMB_EDGE_INSET))
                        .auto_hide(SIDEBAR_SCROLLBAR_AUTO_HIDE_DELAY)
                        .reveal_on_hover(false)
                        .notify_scroll_target(self.target_view),
                ),
        )
    }
}
