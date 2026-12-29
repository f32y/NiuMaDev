use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, OperatingSystem, ParentElement, Pixels, RenderOnce, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::styled_ext::{StyledExt, UiTone, center_box, h_stack};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type DebugSelectorFn = Box<dyn Fn() -> String + 'static>;

/// Compact pill status or metadata badge using semantic surface tints or bordered chip styling.
#[derive(IntoElement)]
pub struct Badge {
    label: SharedString,
    tone: UiTone,
    custom_colors: Option<(Hsla, Hsla)>,
    icon: Option<IconName>,
    leading: Option<AnyElement>,
    compact: bool,
    bordered: bool,
    mono: bool,
    radius: Option<Pixels>,
    debug_selector: Option<DebugSelectorFn>,
    click: Option<(ElementId, ClickHandler)>,
}

impl Badge {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self::new_inner(label.into())
    }

    #[inline(never)]
    fn new_inner(label: SharedString) -> Self {
        Self {
            label,
            tone: UiTone::Neutral,
            custom_colors: None,
            icon: None,
            leading: None,
            compact: false,
            bordered: false,
            mono: false,
            radius: None,
            debug_selector: None,
            click: None,
        }
    }

    pub fn tone(mut self, tone: UiTone) -> Self {
        self.tone = tone;
        self
    }

    /// Overrides the semantic tone with explicit `(foreground, background)` colors.
    pub fn colors(mut self, fg: Hsla, bg: Hsla) -> Self {
        self.custom_colors = Some((fg, bg));
        self
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn leading(self, leading: impl IntoElement) -> Self {
        self.leading_inner(leading.into_any_element())
    }

    #[inline(never)]
    fn leading_inner(mut self, leading: AnyElement) -> Self {
        self.leading = Some(leading);
        self
    }

    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// Renders as a subtle bordered metadata chip (`bg_panel` + `border_subtle`, 5px radius).
    pub fn bordered(mut self) -> Self {
        self.bordered = true;
        self
    }

    /// Renders label text with the theme monospace font family.
    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    pub fn radius(mut self, radius: Pixels) -> Self {
        self.radius = Some(radius);
        self
    }

    pub fn debug_selector(mut self, selector: impl Fn() -> String + 'static) -> Self {
        self.debug_selector = Some(Box::new(selector));
        self
    }

    pub fn on_click(
        mut self,
        id: impl Into<ElementId>,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.click = Some((id.into(), Box::new(handler)));
        self
    }
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let (bg, fg) = if let Some((fg, bg)) = self.custom_colors {
            (bg, fg)
        } else if self.bordered {
            (theme.bg_panel, theme.fg_secondary)
        } else {
            self.tone.soft_colors(theme)
        };

        let (px_val, py_val, text_sz, icon_sz) = if self.bordered {
            (6.0, 1.5, if self.mono { 10.5 } else { 11.0 }, 10.5)
        } else if self.compact {
            (6.0, 1.0, 10.5, 10.5)
        } else {
            (8.0, 2.0, 11.0, 11.0)
        };

        let mut badge = h_stack(4.0)
            .pad_xy(px_val, py_val)
            .bg(bg)
            .text_size(px(text_sz))
            .line_height(px(14.0))
            .font_weight(if self.bordered {
                FontWeight::NORMAL
            } else {
                FontWeight::MEDIUM
            })
            .text_color(fg)
            .flex_shrink_0();

        if let Some(radius) = self.radius {
            badge = badge.rounded(radius);
        } else if self.bordered {
            badge = badge.rounded(px(5.0));
        } else {
            badge = badge.rounded_full();
        }

        if self.bordered {
            badge = badge.border_1().border_color(theme.border_subtle);
        }
        if self.mono {
            badge = badge.font_family(theme.mono_font_family.clone());
        }
        if let Some(selector) = self.debug_selector {
            badge = badge.debug_selector(selector);
        }

        if let Some(leading) = self.leading {
            badge = badge.child(leading);
        } else if let Some(icon) = self.icon {
            badge = badge.child(Icon::new(icon).size(px(icon_sz)).color(fg));
        }

        badge = badge.child(self.label);

        if let Some((id, handler)) = self.click {
            let hover_bg = theme.bg_control_hover;

            return badge
                .id(id)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |ev, window, cx| {
                    cx.stop_propagation();
                    handler(ev, window, cx);
                })
                .into_any_element();
        }

        badge.into_any_element()
    }
}

/// Centered square icon tile with tinted background used in artifact, feed, and modal headers.
#[derive(IntoElement)]
pub struct IconBadge {
    icon: IconName,
    tone: UiTone,
    custom_colors: Option<(Hsla, Hsla)>,
    box_size: Pixels,
    icon_size: Pixels,
    radius: Pixels,
}

impl IconBadge {
    pub fn new(icon: IconName) -> Self {
        Self {
            icon,
            tone: UiTone::Neutral,
            custom_colors: None,
            box_size: px(28.0),
            icon_size: px(14.0),
            radius: px(8.0),
        }
    }

    pub fn tone(mut self, tone: UiTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn colors(mut self, bg: Hsla, fg: Hsla) -> Self {
        self.custom_colors = Some((bg, fg));
        self
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.box_size = size;
        self
    }

    pub fn icon_size(mut self, size: Pixels) -> Self {
        self.icon_size = size;
        self
    }

    pub fn radius(mut self, radius: Pixels) -> Self {
        self.radius = radius;
        self
    }
}

impl RenderOnce for IconBadge {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (bg, fg) = self
            .custom_colors
            .unwrap_or_else(|| self.tone.soft_colors(cx.theme()));

        center_box()
            .size(self.box_size)
            .rounded(self.radius)
            .bg(bg)
            .flex_shrink_0()
            .child(Icon::new(self.icon).size(self.icon_size).color(fg))
    }
}

/// Inline code or file-reference chip matching the soft cool-gray transcript pills.
#[derive(IntoElement)]
pub struct Chip {
    label: SharedString,
    icon: Option<IconName>,
    accent: bool,
}

impl Chip {
    pub fn code(label: impl Into<SharedString>) -> Self {
        Self::code_inner(label.into())
    }

    #[inline(never)]
    fn code_inner(label: SharedString) -> Self {
        Self {
            label,
            icon: None,
            accent: false,
        }
    }

    pub fn file(label: impl Into<SharedString>) -> Self {
        Self::file_inner(label.into())
    }

    #[inline(never)]
    fn file_inner(label: SharedString) -> Self {
        Self {
            label,
            icon: Some(IconName::FileCode),
            accent: true,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }
}

impl RenderOnce for Chip {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let fg = if self.accent {
            theme.accent
        } else {
            theme.fg_primary
        };

        let mut chip = h_stack(4.0)
            .pad_xy(6.0, 1.5)
            .rounded(px(5.0))
            .bg(theme.bg_inline_code)
            .text_size(px(12.0))
            .text_color(fg)
            .flex_shrink_0()
            .font_family(theme.mono_font_family.clone());

        if let Some(icon) = self.icon {
            chip = chip.child(Icon::new(icon).size(px(12.0)).color(fg));
        }

        chip.child(self.label)
    }
}

/// Small semantic status dot.
#[derive(IntoElement)]
pub struct StatusDot {
    tone: UiTone,
    size: f32,
}

impl StatusDot {
    pub fn new(tone: UiTone) -> Self {
        Self { tone, size: 7.0 }
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }
}

impl RenderOnce for StatusDot {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let color = self.tone.color(cx.theme());
        div()
            .size(px(self.size))
            .rounded_full()
            .bg(color)
            .flex_shrink_0()
    }
}

/// Compact keycap label for shortcut hints.
#[derive(IntoElement)]
pub struct Kbd {
    label: SharedString,
}

impl Kbd {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
        }
    }
}

impl RenderOnce for Kbd {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        center_box()
            .pad_xy(6.0, 2.0)
            .surface(5.0, theme.border_subtle, theme.bg_control)
            .text_size(px(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .flex_shrink_0()
            .child(self.label)
    }
}

/// Multi-keycap shortcut chord renderer (`[Ctrl] + [Shift] + [M]` on Windows/Linux,
/// `[⇧] [⌘] [M]` on macOS) styled to match [`Kbd`] without nested wrapper frames.
#[derive(IntoElement)]
pub struct KbdChord {
    chords: Rc<[Vec<SharedString>]>,
}

impl KbdChord {
    pub fn new(chords: Vec<Vec<SharedString>>) -> Self {
        Self {
            chords: Rc::from(chords),
        }
    }

    pub fn from_shared(chords: Rc<[Vec<SharedString>]>) -> Self {
        Self { chords }
    }
}

impl RenderOnce for KbdChord {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let is_mac = cx.platform_info().os == OperatingSystem::Mac;
        let mut container = h_stack(8.0).flex_shrink_0();

        for chord in self.chords.iter() {
            let mut chord_row = h_stack(if is_mac { 3.0 } else { 2.0 }).flex_shrink_0();

            for (index, token) in chord.iter().enumerate() {
                if !is_mac && index > 0 {
                    chord_row = chord_row.child(
                        div()
                            .px(px(1.5))
                            .text_size(px(10.5))
                            .text_color(theme.fg_muted)
                            .child("+"),
                    );
                }

                chord_row = chord_row.child(
                    center_box()
                        .h(px(20.0))
                        .min_w(px(20.0))
                        .px(px(5.5))
                        .surface(5.0, theme.border_subtle, theme.bg_control)
                        .text_size(px(11.0))
                        .line_height(px(14.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_secondary)
                        .flex_shrink_0()
                        .child(token.clone()),
                );
            }

            container = container.child(chord_row);
        }

        container
    }
}
