//! Reusable pane top header bar with left title/status cluster, right action cluster, and bottom hairline.

use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, Pixels, RenderOnce, Styled,
    Window, div, px,
};

use crate::styled_ext::{StyledExt, h_between_gap};
use crate::theme::ActiveTheme;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

/// Standardized pane top header bar with a bottom 1px hairline separator.
#[derive(IntoElement)]
pub struct PaneHeaderBar {
    height: Option<Pixels>,
    pad_x: f32,
    pad_y: f32,
    gap: f32,
    leading: Option<AnyElement>,
    trailing: Option<AnyElement>,
    debug_selector: Option<DebugSelectorFn>,
}

impl PaneHeaderBar {
    /// Creates a 32px-tall pane header bar with 10px horizontal padding.
    pub fn new() -> Self {
        Self {
            height: Some(px(32.0)),
            pad_x: 10.0,
            pad_y: 0.0,
            gap: 8.0,
            leading: None,
            trailing: None,
            debug_selector: None,
        }
    }

    pub fn height(mut self, height: Pixels) -> Self {
        self.height = Some(height);
        self
    }

    /// Lets vertical padding and content height determine the header height instead of a fixed height.
    pub fn auto_height(mut self) -> Self {
        self.height = None;
        self
    }

    pub fn padding(mut self, pad_x: f32, pad_y: f32) -> Self {
        self.pad_x = pad_x;
        self.pad_y = pad_y;
        self
    }

    pub fn gap(mut self, gap_px: f32) -> Self {
        self.gap = gap_px;
        self
    }

    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }
}

impl Default for PaneHeaderBar {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for PaneHeaderBar {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut bar = h_between_gap(self.gap)
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().border_subtle);

        if let Some(height) = self.height {
            bar = bar.h(height).px(px(self.pad_x));
        } else {
            bar = bar.pad_xy(self.pad_x, self.pad_y);
        }

        if let Some(selector) = self.debug_selector {
            bar = bar.debug_selector(selector);
        }

        if let Some(leading) = self.leading {
            bar = bar.child(leading);
        } else {
            bar = bar.child(div().min_w_0());
        }

        if let Some(trailing) = self.trailing {
            bar = bar.child(trailing);
        }

        bar
    }
}
