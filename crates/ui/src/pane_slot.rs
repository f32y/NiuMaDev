//! Single allowed boundary for GPUI `.cached(...)` pane isolation.
//!
//! Only flat, non-nested top-level panes should be mounted through `PaneSlot` so
//! parent containers never set `window.refreshing = true` across cached children.

#[cfg(test)]
#[path = "pane_slot/tests.rs"]
mod tests;

use gpui::{Entity, Pixels, Render, StyleRefinement, Styled, ViewElement};

use crate::styled_ext::StyledExt;

/// Non-nested top-level pane wrapper that isolates GPUI repaint boundaries.
pub struct PaneSlot;

impl PaneSlot {
    /// Mounts a cached pane filling all remaining flex space inside its parent.
    #[allow(clippy::disallowed_methods)]
    #[track_caller]
    pub fn fill<T: Render>(view: Entity<T>) -> ViewElement<Entity<T>> {
        let style = StyleRefinement::default()
            .flex_min_w_0()
            .min_h_0()
            .size_full();
        view.cached_clipped(style)
    }

    /// Mounts a cached vertical pane with a definite width and full parent height.
    #[allow(clippy::disallowed_methods)]
    #[track_caller]
    pub fn width<T: Render>(view: Entity<T>, width: Pixels) -> ViewElement<Entity<T>> {
        let style = StyleRefinement::default().w(width).h_full().flex_shrink_0();
        view.cached_clipped(style)
    }

    /// Mounts a cached horizontal pane with a definite height and full parent width.
    #[allow(clippy::disallowed_methods)]
    #[track_caller]
    pub fn height<T: Render>(view: Entity<T>, height: Pixels) -> ViewElement<Entity<T>> {
        let style = StyleRefinement::default()
            .w_full()
            .h(height)
            .flex_shrink_0();
        view.cached_clipped(style)
    }

    /// Mounts a cached floating overlay strip pinned to the left edge of a relative parent.
    #[allow(clippy::disallowed_methods)]
    #[track_caller]
    pub fn overlay_left<T: Render>(view: Entity<T>, width: Pixels) -> ViewElement<Entity<T>> {
        let style = StyleRefinement::default()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .w(width);

        view.cached_clipped(style)
    }

    /// Mounts a cached floating overlay strip pinned to the right edge of a relative parent.
    #[allow(clippy::disallowed_methods)]
    #[track_caller]
    pub fn overlay_right<T: Render>(view: Entity<T>, width: Pixels) -> ViewElement<Entity<T>> {
        let style = StyleRefinement::default()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(width);

        view.cached_clipped(style)
    }
}
