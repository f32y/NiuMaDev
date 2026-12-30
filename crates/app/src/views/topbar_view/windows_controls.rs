//! Windows native-styled caption controls (Minimize / Maximize / Restore / Close) for [`TopbarRightCluster`].

use gpui::{
    App, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Rgba,
    StatefulInteractiveElement, Styled, Window, WindowControlArea, div, px, svg,
};
use nmd_platform::capabilities::capabilities;
use nmd_ui::{ActiveTheme, IconName, system_font_catalog_snapshot};

use crate::app_state::PlatformFontDefaults;
use crate::views::topbar_view::TopbarRightCluster;
use crate::window::WINDOWS_CAPTION_BUTTON_WIDTH;

#[derive(Clone, Copy)]
enum WindowsCaptionButtonType {
    Minimize,
    Maximize,
    Restore,
    Close,
}

impl WindowsCaptionButtonType {
    fn id(self) -> &'static str {
        match self {
            Self::Minimize => "topbar-window-minimize",
            Self::Maximize => "topbar-window-maximize",
            Self::Restore => "topbar-window-restore",
            Self::Close => "topbar-window-close",
        }
    }

    fn debug_selector(self) -> &'static str {
        match self {
            Self::Minimize => "window-control-minimize",
            Self::Maximize => "window-control-maximize",
            Self::Restore => "window-control-restore",
            Self::Close => "window-control-close",
        }
    }

    fn control_area(self) -> WindowControlArea {
        match self {
            Self::Minimize => WindowControlArea::Min,
            Self::Maximize | Self::Restore => WindowControlArea::Max,
            Self::Close => WindowControlArea::Close,
        }
    }

    fn fluent_glyph(self) -> &'static str {
        match self {
            Self::Minimize => "\u{e921}",
            Self::Maximize => "\u{e922}",
            Self::Restore => "\u{e923}",
            Self::Close => "\u{e8bb}",
        }
    }

    fn fallback_icon(self) -> IconName {
        match self {
            Self::Minimize => IconName::Minus,
            Self::Maximize => IconName::Square,
            Self::Restore => IconName::Copy,
            Self::Close => IconName::X,
        }
    }
}

pub(super) fn resolve_windows_caption_font(cx: &App) -> Option<&'static str> {
    if let Some(defaults) = cx
        .try_global::<PlatformFontDefaults>()
        .filter(|d| d.resolved)
    {
        return defaults.windows_caption_font;
    }
    let (Some(catalog), _) = system_font_catalog_snapshot(cx) else {
        return None;
    };

    capabilities()
        .fonts
        .caption_candidates
        .iter()
        .copied()
        .find(|candidate| catalog.contains_case_insensitive(candidate))
}

impl TopbarRightCluster {
    pub(super) fn render_windows_controls(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let maximize_kind = if window.is_maximized() {
            WindowsCaptionButtonType::Restore
        } else {
            WindowsCaptionButtonType::Maximize
        };

        let mut strip = div()
            .id("topbar-window-controls")
            .debug_selector(|| "topbar-window-controls".to_string())
            .flex()
            .items_stretch()
            .flex_shrink_0()
            .h_full();

        if let Some(font_family) = self.windows_caption_font {
            strip = strip.font_family(font_family);
        }

        strip
            .child(self.render_windows_caption_button(
                WindowsCaptionButtonType::Minimize,
                window,
                cx,
            ))
            .child(self.render_windows_caption_button(maximize_kind, window, cx))
            .child(self.render_windows_caption_button(WindowsCaptionButtonType::Close, window, cx))
    }

    fn render_windows_caption_button(
        &self,
        ty: WindowsCaptionButtonType,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        let enabled = match ty {
            WindowsCaptionButtonType::Minimize => window.is_minimizable(),
            WindowsCaptionButtonType::Maximize | WindowsCaptionButtonType::Restore => {
                window.is_resizable()
            }
            WindowsCaptionButtonType::Close => true,
        };

        let base_fg = if !enabled {
            theme.fg_muted.opacity(0.45)
        } else if self.is_window_active {
            theme.fg_secondary
        } else {
            theme.fg_muted
        };

        let (hover_bg, hover_fg, active_bg, active_fg) = match ty {
            WindowsCaptionButtonType::Close => {
                let close_red: Hsla = Rgba {
                    r: 232.0 / 255.0,
                    g: 17.0 / 255.0,
                    b: 35.0 / 255.0,
                    a: 1.0,
                }
                .into();

                (
                    close_red,
                    gpui::white(),
                    close_red.opacity(0.85),
                    gpui::white().opacity(0.9),
                )
            }
            _ => (
                theme.bg_control_hover,
                theme.fg_primary,
                theme.bg_control_active,
                theme.fg_primary,
            ),
        };

        let group_name = ty.id();

        // Occlude the parent Drag hitbox so WM_NCHITTEST resolves HTMINBUTTON, HTMAXBUTTON
        // (including Windows 11 Snap Layouts), and HTCLOSE directly.
        let mut button = div()
            .id(ty.id())
            .group(group_name)
            .debug_selector(move || ty.debug_selector().to_string())
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .w(px(WINDOWS_CAPTION_BUTTON_WIDTH))
            .h_full()
            .text_size(px(10.0))
            .font_weight(FontWeight::NORMAL)
            .text_color(base_fg)
            .window_control_area(ty.control_area());

        if enabled {
            button = button
                .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                .active(move |style| style.bg(active_bg).text_color(active_fg));
        }

        if self.windows_caption_font.is_some() {
            button.child(ty.fluent_glyph())
        } else {
            let mut icon = svg()
                .path(ty.fallback_icon().path())
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(base_fg);

            if enabled {
                icon = icon.group_hover(group_name, move |style| style.text_color(hover_fg));
            }

            button.child(icon)
        }
    }
}
