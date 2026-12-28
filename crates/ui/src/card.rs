//! Clean rounded card container used for summaries, diff rollups, and dialogs.

use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, RenderOnce, Styled, Window, px,
};

use crate::styled_ext::{StyledExt, v_flex};
use crate::surface::SurfaceRim;
use crate::theme::ActiveTheme;

type DebugSelectorFn = Box<dyn FnOnce() -> String + 'static>;

/// Clean rounded card container used for summaries, diff rollups, and dialogs.
#[derive(IntoElement)]
pub struct Card {
    glass: bool,
    hairline: bool,
    fill_height: bool,
    padding: f32,
    debug_selector: Option<DebugSelectorFn>,
    children: Vec<AnyElement>,
}

impl Card {
    pub fn new() -> Self {
        Self {
            glass: false,
            hairline: false,
            fill_height: false,
            padding: 14.0,
            debug_selector: None,
            children: Vec::new(),
        }
    }

    pub fn glass(mut self) -> Self {
        self.glass = true;
        self
    }

    pub fn hairline(mut self) -> Self {
        self.hairline = true;
        self
    }

    /// Stretches the card vertically (`h_full`) to match sibling cards in equal-height flex rows.
    pub fn fill_height(mut self) -> Self {
        self.fill_height = true;
        self
    }

    pub fn padding(mut self, padding: f32) -> Self {
        self.padding = padding;
        self
    }

    pub fn debug_selector(mut self, selector: impl FnOnce() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    pub fn child(self, child: impl IntoElement) -> Self {
        self.push_child(child.into_any_element())
    }

    #[inline(never)]
    fn push_child(mut self, child: AnyElement) -> Self {
        self.children.push(child);
        self
    }
}

impl Default for Card {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Card {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut card = v_flex().relative().w_full().p(px(self.padding)).surface(
            12.0,
            theme.border_subtle,
            theme.bg_panel,
        );

        if self.fill_height {
            card = card.h_full();
        }
        if let Some(selector) = self.debug_selector {
            card = card.debug_selector(selector);
        }
        if self.glass {
            card = card.shadow(theme.shadow_glass.clone());
        }

        if self.glass || self.hairline {
            let mut rim = SurfaceRim::new(px(12.0));

            if self.glass {
                rim = rim.top_specular(theme.surface_specular_top);
            }
            if self.hairline {
                rim = rim.hairline(theme.surface_hairline);
            }

            card = card.child(rim);
        }

        for child in self.children {
            card = card.child(child);
        }

        card
    }
}
