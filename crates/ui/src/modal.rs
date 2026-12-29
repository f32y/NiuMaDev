use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Bounds, Corners, CursorStyle, DispatchPhase, ElementId, FocusHandle,
    FontWeight, HitboxBehavior, Hsla, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, OperatingSystem, ParentElement, Pixels, Point,
    RenderOnce, ScrollHandle, SharedString, Size, Styled, Window, canvas, deferred, div, fill,
    point, px, size,
};

use crate::assets::IconName;
use crate::button::{Button, ButtonVariant, IconButton};
use crate::checkbox::Checkbox;
use crate::icon::Icon;
use crate::menu_nav::is_unmodified_enter;
use crate::overlay_host::{
    EscapeAction, OVERLAY_PRIORITY_CONFIRM, OVERLAY_PRIORITY_DIALOG, OverlayAction,
};
use crate::overlay_transition::{
    OverlayMotion, overlay_backdrop_transition, overlay_surface_transition,
};
use crate::scroll_area::ScrollArea;
use crate::styled_ext::{StyledExt, UiSize, UiTone, h_between, h_stack, text_el, v_flex, v_stack};
use crate::theme::ActiveTheme;

type CheckboxHandler = Rc<dyn Fn(&bool, &mut Window, &mut App)>;

type ModalResizeHandler = Rc<dyn Fn(Size<Pixels>, &mut Window, &mut App)>;

const RESIZE_HANDLE_OUTER_PX: f32 = 4.0;
const RESIZE_HANDLE_INNER_PX: f32 = 2.0;
const RESIZE_CORNER_INNER_PX: f32 = 8.0;
const RESIZE_INDICATOR_THICKNESS_PX: f32 = 2.0;
const RESIZE_INDICATOR_CORNER_INSET_PX: f32 = 18.0;

/// Configuration for interactive edge- and corner-drag resizing on a centered [`ModalDialog`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModalResizeConfig {
    pub min_width: Pixels,
    pub min_height: Pixels,
    pub max_width: Option<Pixels>,
    pub max_height: Option<Pixels>,
}

impl ModalResizeConfig {
    pub const fn new(min_width: Pixels, min_height: Pixels) -> Self {
        Self {
            min_width,
            min_height,
            max_width: None,
            max_height: None,
        }
    }

    pub const fn max_width(mut self, max_width: Pixels) -> Self {
        self.max_width = Some(max_width);
        self
    }

    pub const fn max_height(mut self, max_height: Pixels) -> Self {
        self.max_height = Some(max_height);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModalResizeEdge {
    North,
    South,
    East,
    West,
    NorthWest,
    NorthEast,
    SouthWest,
    SouthEast,
}

impl ModalResizeEdge {
    const fn cursor_style(self) -> CursorStyle {
        match self {
            Self::North | Self::South => CursorStyle::ResizeUpDown,
            Self::East | Self::West => CursorStyle::ResizeLeftRight,
            Self::NorthWest | Self::SouthEast => CursorStyle::ResizeUpLeftDownRight,
            Self::NorthEast | Self::SouthWest => CursorStyle::ResizeUpRightDownLeft,
        }
    }

    const fn axis_signs(self) -> (f32, f32) {
        match self {
            Self::North => (0.0, -1.0),
            Self::South => (0.0, 1.0),
            Self::East => (1.0, 0.0),
            Self::West => (-1.0, 0.0),
            Self::NorthWest => (-1.0, -1.0),
            Self::NorthEast => (1.0, -1.0),
            Self::SouthWest => (-1.0, 1.0),
            Self::SouthEast => (1.0, 1.0),
        }
    }

    const fn highlights_sides(self) -> (bool, bool, bool, bool) {
        match self {
            Self::North => (true, false, false, false),
            Self::South => (false, true, false, false),
            Self::West => (false, false, true, false),
            Self::East => (false, false, false, true),
            Self::NorthWest => (true, false, true, false),
            Self::NorthEast => (true, false, false, true),
            Self::SouthWest => (false, true, true, false),
            Self::SouthEast => (false, true, false, true),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ActiveModalResize {
    edge: ModalResizeEdge,
    start_pos: Point<Pixels>,
    start_size: Size<Pixels>,
    last_size: Size<Pixels>,
    changed: bool,
}

#[derive(Default)]
struct ModalResizeState {
    active: Option<ActiveModalResize>,
}

fn modal_resize_handle_rects(card: Bounds<Pixels>) -> [(ModalResizeEdge, Bounds<Pixels>); 8] {
    let x0 = f32::from(card.left());
    let x1 = f32::from(card.right());
    let y0 = f32::from(card.top());
    let y1 = f32::from(card.bottom());
    let w = f32::from(card.size.width);
    let h = f32::from(card.size.height);

    let edge_thick = RESIZE_HANDLE_OUTER_PX + RESIZE_HANDLE_INNER_PX;
    let corner = RESIZE_HANDLE_OUTER_PX + RESIZE_CORNER_INNER_PX;
    let edge_w = (w - RESIZE_CORNER_INNER_PX * 2.0).max(0.0);
    let edge_h = (h - RESIZE_CORNER_INNER_PX * 2.0).max(0.0);

    [
        (
            ModalResizeEdge::North,
            Bounds::new(
                point(
                    px(x0 + RESIZE_CORNER_INNER_PX),
                    px(y0 - RESIZE_HANDLE_OUTER_PX),
                ),
                size(px(edge_w), px(edge_thick)),
            ),
        ),
        (
            ModalResizeEdge::South,
            Bounds::new(
                point(
                    px(x0 + RESIZE_CORNER_INNER_PX),
                    px(y1 - RESIZE_HANDLE_INNER_PX),
                ),
                size(px(edge_w), px(edge_thick)),
            ),
        ),
        (
            ModalResizeEdge::West,
            Bounds::new(
                point(
                    px(x0 - RESIZE_HANDLE_OUTER_PX),
                    px(y0 + RESIZE_CORNER_INNER_PX),
                ),
                size(px(edge_thick), px(edge_h)),
            ),
        ),
        (
            ModalResizeEdge::East,
            Bounds::new(
                point(
                    px(x1 - RESIZE_HANDLE_INNER_PX),
                    px(y0 + RESIZE_CORNER_INNER_PX),
                ),
                size(px(edge_thick), px(edge_h)),
            ),
        ),
        (
            ModalResizeEdge::NorthWest,
            Bounds::new(
                point(
                    px(x0 - RESIZE_HANDLE_OUTER_PX),
                    px(y0 - RESIZE_HANDLE_OUTER_PX),
                ),
                size(px(corner), px(corner)),
            ),
        ),
        (
            ModalResizeEdge::NorthEast,
            Bounds::new(
                point(
                    px(x1 - RESIZE_CORNER_INNER_PX),
                    px(y0 - RESIZE_HANDLE_OUTER_PX),
                ),
                size(px(corner), px(corner)),
            ),
        ),
        (
            ModalResizeEdge::SouthWest,
            Bounds::new(
                point(
                    px(x0 - RESIZE_HANDLE_OUTER_PX),
                    px(y1 - RESIZE_CORNER_INNER_PX),
                ),
                size(px(corner), px(corner)),
            ),
        ),
        (
            ModalResizeEdge::SouthEast,
            Bounds::new(
                point(
                    px(x1 - RESIZE_CORNER_INNER_PX),
                    px(y1 - RESIZE_CORNER_INNER_PX),
                ),
                size(px(corner), px(corner)),
            ),
        ),
    ]
}

/// Computes the next size for a centered modal dragged from `edge`, applying symmetric `2x` deltas
/// so the dragged edge tracks the cursor while the modal stays centered in the viewport.
fn compute_resized_modal_size(
    edge: ModalResizeEdge,
    start_pos: Point<Pixels>,
    current_pos: Point<Pixels>,
    start_size: Size<Pixels>,
    config: ModalResizeConfig,
    viewport: Size<Pixels>,
    backdrop_padding: Pixels,
) -> Size<Pixels> {
    let avail_w = (f32::from(viewport.width) - f32::from(backdrop_padding) * 2.0).max(1.0);
    let avail_h = (f32::from(viewport.height) - f32::from(backdrop_padding) * 2.0).max(1.0);

    let max_w = config
        .max_width
        .map_or(avail_w, |m| f32::from(m).min(avail_w))
        .max(1.0);
    let max_h = config
        .max_height
        .map_or(avail_h, |m| f32::from(m).min(avail_h))
        .max(1.0);
    let min_w = f32::from(config.min_width).min(max_w);
    let min_h = f32::from(config.min_height).min(max_h);

    let (sx, sy) = edge.axis_signs();
    let start_w = f32::from(start_size.width);
    let start_h = f32::from(start_size.height);

    let next_w = if sx != 0.0 {
        let dx = f32::from(current_pos.x) - f32::from(start_pos.x);
        (start_w + sx * dx * 2.0).round().clamp(min_w, max_w)
    } else {
        start_w.round().clamp(min_w, max_w)
    };

    let next_h = if sy != 0.0 {
        let dy = f32::from(current_pos.y) - f32::from(start_pos.y);
        (start_h + sy * dy * 2.0).round().clamp(min_h, max_h)
    } else {
        start_h.round().clamp(min_h, max_h)
    };

    size(px(next_w), px(next_h))
}

fn paint_modal_resize_indicator(
    edge: ModalResizeEdge,
    card_bounds: Bounds<Pixels>,
    accent: Hsla,
    window: &mut Window,
) {
    let (top, bottom, left, right) = edge.highlights_sides();
    let inset = RESIZE_INDICATOR_CORNER_INSET_PX;
    let thick = RESIZE_INDICATOR_THICKNESS_PX;
    let radius = Corners::all(px(thick * 0.5));
    let h_len = (f32::from(card_bounds.size.width) - inset * 2.0).max(0.0);
    let v_len = (f32::from(card_bounds.size.height) - inset * 2.0).max(0.0);
    let mut paint_bar = |rect| window.paint_quad(fill(rect, accent).corner_radii(radius));

    if top && h_len > 0.0 {
        paint_bar(Bounds::new(
            point(card_bounds.left() + px(inset), card_bounds.top()),
            size(px(h_len), px(thick)),
        ));
    }

    if bottom && h_len > 0.0 {
        paint_bar(Bounds::new(
            point(
                card_bounds.left() + px(inset),
                card_bounds.bottom() - px(thick),
            ),
            size(px(h_len), px(thick)),
        ));
    }

    if left && v_len > 0.0 {
        paint_bar(Bounds::new(
            point(card_bounds.left(), card_bounds.top() + px(inset)),
            size(px(thick), px(v_len)),
        ));
    }

    if right && v_len > 0.0 {
        paint_bar(Bounds::new(
            point(
                card_bounds.right() - px(thick),
                card_bounds.top() + px(inset),
            ),
            size(px(thick), px(v_len)),
        ));
    }
}

macro_rules! noinline_setters {
    ($($name:ident($arg:ty => $conv:expr) -> $inner:ident($ty:ty) |$this:ident, $v:ident| $body:expr;)*) => {
        $(
            pub fn $name(self, value: $arg) -> Self { self.$inner(($conv)(value)) }
            #[inline(never)]
            fn $inner(mut self, $v: $ty) -> Self { let $this = &mut self; $body; self }
        )*
    };
}

/// Semantic emphasis for [`ConfirmDialog`] headers, icons, and keyboard default actions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ConfirmTone {
    #[default]
    Neutral,
    Warning,
    Danger,
}

impl ConfirmTone {
    pub const fn ui_tone(self) -> UiTone {
        match self {
            Self::Neutral => UiTone::Neutral,
            Self::Warning => UiTone::Warn,
            Self::Danger => UiTone::Danger,
        }
    }
}

impl From<ConfirmTone> for UiTone {
    fn from(tone: ConfirmTone) -> Self {
        tone.ui_tone()
    }
}

/// Platform-ordered modal action footer pairing a secondary/cancel action, an optional
/// middle action, and a primary action.
#[derive(IntoElement)]
pub struct ModalFooter {
    secondary: AnyElement,
    extra: Option<AnyElement>,
    primary: AnyElement,
}

impl ModalFooter {
    pub fn new(secondary: impl IntoElement, primary: impl IntoElement) -> Self {
        Self {
            secondary: secondary.into_any_element(),
            extra: None,
            primary: primary.into_any_element(),
        }
    }

    pub fn with_extra(
        secondary: impl IntoElement,
        extra: impl IntoElement,
        primary: impl IntoElement,
    ) -> Self {
        Self {
            secondary: secondary.into_any_element(),
            extra: Some(extra.into_any_element()),
            primary: primary.into_any_element(),
        }
    }
}

impl RenderOnce for ModalFooter {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut row = h_stack(8.0);

        if cx.platform_info().os == OperatingSystem::Windows {
            row = row.child(self.primary);

            if let Some(extra) = self.extra {
                row = row.child(extra);
            }

            row.child(self.secondary)
        } else {
            row = row.child(self.secondary);

            if let Some(extra) = self.extra {
                row = row.child(extra);
            }

            row.child(self.primary)
        }
    }
}

/// Centered Antigravity-style modal dialog rendered in a deferred full-window overlay layer.
#[derive(IntoElement)]
pub struct ModalDialog {
    id: SharedString,
    title: Option<SharedString>,
    subtitle: Option<SharedString>,
    header_icon: Option<AnyElement>,
    width: Pixels,
    height: Option<Pixels>,
    max_height: Option<Pixels>,
    backdrop_padding: Pixels,
    bleed_body: bool,
    scrollable_body: bool,
    body_scroll_handle: Option<ScrollHandle>,
    show_close_button: bool,
    dismiss_on_backdrop: bool,
    open: bool,
    priority: usize,
    focus_handle: Option<FocusHandle>,
    body: Option<AnyElement>,
    footer: Option<AnyElement>,
    on_close: Option<OverlayAction>,
    on_escape: Option<EscapeAction>,
    on_enter: Option<OverlayAction>,
    resize: Option<ModalResizeConfig>,
    on_resize: Option<ModalResizeHandler>,
    on_resize_end: Option<ModalResizeHandler>,
    on_resize_reset: Option<OverlayAction>,
}

impl ModalDialog {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self::new_inner(id.into())
    }

    #[inline(never)]
    fn new_inner(id: SharedString) -> Self {
        Self {
            id,
            title: None,
            subtitle: None,
            header_icon: None,
            width: px(520.0),
            height: None,
            max_height: None,
            backdrop_padding: px(24.0),
            bleed_body: false,
            scrollable_body: false,
            body_scroll_handle: None,
            show_close_button: true,
            dismiss_on_backdrop: true,
            open: true,
            priority: OVERLAY_PRIORITY_DIALOG,
            focus_handle: None,
            body: None,
            footer: None,
            on_close: None,
            on_escape: None,
            on_enter: None,
            resize: None,
            on_resize: None,
            on_resize_end: None,
            on_resize_reset: None,
        }
    }

    noinline_setters!(
        title(impl Into<SharedString> => Into::into) -> title_inner(SharedString) |this, v| this.title = Some(v);
        subtitle(impl Into<SharedString> => Into::into) -> subtitle_inner(SharedString) |this, v| this.subtitle = Some(v);
        header_icon(impl IntoElement => IntoElement::into_any_element) -> header_icon_inner(AnyElement) |this, v| this.header_icon = Some(v);
        body(impl IntoElement => IntoElement::into_any_element) -> body_inner(AnyElement) |this, v| this.body = Some(v);
        footer(impl IntoElement => IntoElement::into_any_element) -> footer_inner(AnyElement) |this, v| this.footer = Some(v);
        on_close(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_close_rc(OverlayAction) |this, v| this.on_close = Some(v);
        on_escape(impl Fn(&mut Window, &mut App) -> bool + 'static => Rc::new) -> on_escape_rc(EscapeAction) |this, v| this.on_escape = Some(v);
        on_enter(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_enter_rc(OverlayAction) |this, v| this.on_enter = Some(v);
        on_resize(impl Fn(Size<Pixels>, &mut Window, &mut App) + 'static => Rc::new) -> on_resize_rc(ModalResizeHandler) |this, v| this.on_resize = Some(v);
        on_resize_end(impl Fn(Size<Pixels>, &mut Window, &mut App) + 'static => Rc::new) -> on_resize_end_rc(ModalResizeHandler) |this, v| this.on_resize_end = Some(v);
        on_resize_reset(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_resize_reset_rc(OverlayAction) |this, v| this.on_resize_reset = Some(v);
    );

    define_setters!(@val
        width(Pixels) => width;
        backdrop_padding(Pixels) => backdrop_padding;
        show_close_button(bool) => show_close_button;
        dismiss_on_backdrop(bool) => dismiss_on_backdrop;
        open(bool) => open;
        priority(usize) => priority;
    );

    define_setters!(@opt
        height(Pixels) => height;
        max_height(Pixels) => max_height;
        focus_handle(FocusHandle) => focus_handle;
        resizable(ModalResizeConfig) => resize;
    );

    pub fn bleed_body(mut self) -> Self {
        self.bleed_body = true;
        self
    }

    /// Wraps the dialog body in a viewport-capped auto-hiding [`ScrollArea`] so tall forms
    /// scroll cleanly without overflowing the window while keeping header and footer pinned.
    pub fn scrollable_body(mut self) -> Self {
        self.scrollable_body = true;
        self
    }

    /// Enables [`Self::scrollable_body`] and binds an external `ScrollHandle` for programmatic
    /// scroll control or testing.
    pub fn body_scroll_handle(mut self, handle: ScrollHandle) -> Self {
        self.scrollable_body = true;
        self.body_scroll_handle = Some(handle);
        self
    }
}

impl RenderOnce for ModalDialog {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let debug_card_id = self.id.clone();
        let has_header = self.title.is_some()
            || self.subtitle.is_some()
            || self.header_icon.is_some()
            || self.show_close_button;
        let has_subtitle = self.subtitle.is_some();
        let has_footer = self.footer.is_some();

        let is_resizable = self.resize.is_some();

        let mut card = v_flex()
            .id((self.id.clone(), 1usize))
            .debug_selector(move || format!("modal-card:{debug_card_id}"))
            .relative()
            .max_w_full()
            .max_h_full()
            .surface(16.0, theme.border_strong, theme.bg_panel)
            .shadow(theme.shadow_dialog.clone())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if is_resizable {
            card = card
                .min_w_0()
                .min_h_0()
                .w_full()
                .when(self.height.is_some(), |c| c.h_full());
        } else {
            card = card
                .w(self.width)
                .when_some(self.height, |c, h| c.h(h))
                .when_some(self.max_height, |c, max_h| c.max_h(max_h));
        }

        if has_header {
            let title_col = v_stack(4.0)
                .flex_min_w_0()
                .when_some(self.title, |col, t| {
                    col.child(text_el(17.0, theme.fg_primary, t).font_weight(FontWeight::SEMIBOLD))
                })
                .when_some(self.subtitle, |col, s| {
                    col.child(text_el(13.0, theme.fg_muted, s))
                });

            let cluster = div()
                .flex()
                .items_start()
                .gap(px(12.0))
                .flex_min_w_0()
                .when_some(self.header_icon, |cl, icon| cl.child(icon))
                .child(title_col);

            let mut header = div()
                .flex()
                .flex_shrink_0()
                .items_start()
                .justify_between()
                .gap(px(12.0))
                .px(px(24.0))
                .pt(px(22.0))
                .pb(px(12.0))
                .child(cluster);

            if self.show_close_button {
                let mut btn = IconButton::new((self.id.clone(), 2usize), IconName::X)
                    .size(UiSize::Sm)
                    .outline()
                    .rounded_full();

                if let Some(close) = self.on_close.as_ref().map(Rc::clone) {
                    btn = btn.on_click(move |_, window, cx| close(window, cx));
                }

                header = header.child(btn);
            }

            card = card.child(header);
        }

        if let Some(body) = self.body {
            if self.scrollable_body {
                let viewport_card_max = (f32::from(window.viewport_size().height)
                    - f32::from(self.backdrop_padding) * 2.0)
                    .max(180.0);

                let card_cap = self
                    .height
                    .or(self.max_height)
                    .map_or(viewport_card_max, |limit| {
                        f32::from(limit).min(viewport_card_max)
                    });

                let chrome_reserve = if has_header {
                    if has_subtitle { 96.0 } else { 72.0 }
                } else {
                    0.0
                } + if has_footer { 68.0 } else { 0.0 };
                let max_body_h = px((card_cap - chrome_reserve).max(120.0));
                let scroll_debug_id = self.id.clone();

                let mut scroll = ScrollArea::bounded(
                    (ElementId::from(self.id.clone()), "body-scroll"),
                    max_body_h,
                )
                .debug_selector(move || format!("modal-body-scroll:{scroll_debug_id}"));

                if let Some(handle) = self.body_scroll_handle {
                    scroll = scroll.handle(handle);
                }
                if !self.bleed_body {
                    scroll = scroll.px(px(24.0)).pb(px(20.0));
                }

                card = card.child(scroll.child(body));
            } else {
                card = card.child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .when(!self.bleed_body, |w| w.px(px(24.0)).pb(px(20.0)))
                        .child(body),
                );
            }
        }

        if let Some(footer) = self.footer {
            card = card.child(
                h_stack(8.0)
                    .flex_shrink_0()
                    .justify_end()
                    .pad_xy(24.0, 16.0)
                    .bg(theme.bg_panel)
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(footer),
            );
        }

        let resize_accent = theme.accent.opacity(0.85);
        let backdrop_color = theme.backdrop_dialog;

        let (surface, resize_state_for_escape): (
            AnyElement,
            Option<gpui::Entity<ModalResizeState>>,
        ) = if let Some(resize_config) = self.resize {
            let resize_state = window.use_keyed_state((self.id.clone(), 102usize), cx, |_, _| {
                ModalResizeState::default()
            });

            if !self.open && resize_state.read(cx).active.is_some() {
                resize_state.update(cx, |state, _| {
                    state.active = None;
                });
            }

            let mut wrapper = v_flex()
                .relative()
                .min_w_0()
                .min_h_0()
                .w(self.width)
                .max_w_full()
                .max_h_full()
                .when_some(self.height, |el, h| el.h(h))
                .when_some(self.max_height, |el, max_h| el.max_h(max_h))
                .child(card);

            if self.open {
                let active_edge = resize_state.read(cx).active.map(|drag| drag.edge);
                let accent = resize_accent;
                let backdrop_padding = self.backdrop_padding;
                let on_resize = self.on_resize;
                let on_resize_end = self.on_resize_end;
                let on_resize_reset = self.on_resize_reset;
                let resize_state_overlay = resize_state.clone();

                let resize_overlay = canvas(
                    |bounds, window, _cx| {
                        let card_bounds =
                            Bounds::new(
                                point(
                                    bounds.origin.x + px(RESIZE_HANDLE_OUTER_PX),
                                    bounds.origin.y + px(RESIZE_HANDLE_OUTER_PX),
                                ),
                                size(
                                    px((f32::from(bounds.size.width)
                                        - RESIZE_HANDLE_OUTER_PX * 2.0)
                                        .max(0.0)),
                                    px((f32::from(bounds.size.height)
                                        - RESIZE_HANDLE_OUTER_PX * 2.0)
                                        .max(0.0)),
                                ),
                            );

                        let handles = modal_resize_handle_rects(card_bounds).map(|(edge, rect)| {
                            (f32::from(rect.size.width) > 0.0 && f32::from(rect.size.height) > 0.0)
                                .then(|| (edge, window.insert_hitbox(rect, HitboxBehavior::Normal)))
                        });

                        (card_bounds, handles)
                    },
                    move |_bounds, (card_bounds, handles), window, _cx| {
                        for &(edge, ref hb) in handles.iter().flatten() {
                            window.set_cursor_style(edge.cursor_style(), hb);
                        }

                        if let Some(edge) = active_edge {
                            window.set_window_cursor_style(edge.cursor_style());
                            paint_modal_resize_indicator(edge, card_bounds, accent, window);
                        }

                        let state_down = resize_state_overlay.clone();
                        let reset_down = on_resize_reset.clone();

                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                                return;
                            }

                            let Some(edge) = handles
                                .iter()
                                .rev()
                                .flatten()
                                .find(|(_, hb)| hb.is_hovered(window))
                                .map(|(edge, _)| *edge)
                            else {
                                return;
                            };

                            cx.stop_propagation();

                            if event.click_count >= 2 {
                                state_down.update(cx, |state, cx| {
                                    if state.active.take().is_some() {
                                        cx.notify();
                                    }
                                });

                                if let Some(handler) = &reset_down {
                                    handler(window, cx);
                                }

                                return;
                            }

                            state_down.update(cx, |state, cx| {
                                state.active = Some(ActiveModalResize {
                                    edge,
                                    start_pos: event.position,
                                    start_size: card_bounds.size,
                                    last_size: card_bounds.size,
                                    changed: false,
                                });

                                cx.notify();
                            });
                        });

                        let state_move = resize_state_overlay.clone();
                        let resize_move = on_resize.clone();
                        let resize_end_move = on_resize_end.clone();

                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble {
                                return;
                            }

                            let Some(active) = state_move.read(cx).active else {
                                return;
                            };

                            if event.pressed_button != Some(MouseButton::Left) {
                                state_move.update(cx, |state, cx| {
                                    state.active = None;
                                    cx.notify();
                                });

                                if active.changed
                                    && let Some(handler) = &resize_end_move
                                {
                                    handler(active.last_size, window, cx);
                                }

                                return;
                            }

                            cx.stop_propagation();

                            let next_size = compute_resized_modal_size(
                                active.edge,
                                active.start_pos,
                                event.position,
                                active.start_size,
                                resize_config,
                                window.viewport_size(),
                                backdrop_padding,
                            );

                            let dw = (f32::from(next_size.width)
                                - f32::from(active.last_size.width))
                            .abs();
                            let dh = (f32::from(next_size.height)
                                - f32::from(active.last_size.height))
                            .abs();

                            if dw >= 1.0 || dh >= 1.0 {
                                state_move.update(cx, |state, _| {
                                    if let Some(drag) = state.active.as_mut() {
                                        drag.last_size = next_size;
                                        drag.changed = true;
                                    }
                                });

                                if let Some(handler) = &resize_move {
                                    handler(next_size, window, cx);
                                }
                            }
                        });

                        let state_up = resize_state_overlay.clone();
                        let resize_end_up = on_resize_end.clone();

                        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                                return;
                            }

                            let Some(active) = state_up.read(cx).active else {
                                return;
                            };

                            cx.stop_propagation();

                            state_up.update(cx, |state, cx| {
                                state.active = None;
                                cx.notify();
                            });

                            if active.changed
                                && let Some(handler) = &resize_end_up
                            {
                                handler(active.last_size, window, cx);
                            }
                        });
                    },
                )
                .absolute()
                .top(px(-RESIZE_HANDLE_OUTER_PX))
                .bottom(px(-RESIZE_HANDLE_OUTER_PX))
                .left(px(-RESIZE_HANDLE_OUTER_PX))
                .right(px(-RESIZE_HANDLE_OUTER_PX));

                wrapper = wrapper.child(resize_overlay);
            }

            (wrapper.into_any_element(), Some(resize_state))
        } else {
            (card.into_any_element(), None)
        };

        let animated_card = overlay_surface_transition(
            (self.id.clone(), 100usize),
            self.open,
            OverlayMotion::dialog(),
            surface,
        );

        let mut backdrop = div()
            .id(self.id.clone())
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p(self.backdrop_padding)
            .child(animated_card)
            .when_some(self.focus_handle, |b, handle| b.track_focus(&handle));

        if self.open {
            let on_close_key = self.on_close.as_ref().map(Rc::clone);
            let (on_escape, on_enter) = (self.on_escape, self.on_enter);

            backdrop = backdrop
                .occlude()
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        let consumed = on_escape.as_ref().is_some_and(|f| {
                            cx.stop_propagation();
                            f(window, cx)
                        });

                        if !consumed && let Some(close) = &on_close_key {
                            if let Some(state) = &resize_state_for_escape {
                                state.update(cx, |s, _| {
                                    s.active = None;
                                });
                            }

                            cx.stop_propagation();
                            close(window, cx);
                        }
                    } else if is_unmodified_enter(event)
                        && let Some(enter) = &on_enter
                    {
                        cx.stop_propagation();
                        enter(window, cx);
                    }
                })
                .when_some(
                    self.dismiss_on_backdrop.then_some(self.on_close).flatten(),
                    |b, close| {
                        b.on_mouse_down(MouseButton::Left, move |_, window, cx| {
                            cx.stop_propagation();
                            close(window, cx);
                        })
                    },
                );
        }

        deferred(overlay_backdrop_transition(
            (self.id, 101usize),
            self.open,
            backdrop_color,
            backdrop,
        ))
        .with_priority(self.priority)
    }
}

struct ConfirmCheckbox {
    label: SharedString,
    checked: bool,
    on_toggle: CheckboxHandler,
}

struct ConfirmExtraAction {
    label: SharedString,
    variant: ButtonVariant,
    debug_selector: Option<SharedString>,
    on_click: OverlayAction,
}

/// Opinionated confirmation modal with semantic tones, optional checkbox, custom body content,
/// optional third action, platform-native button ordering, and safe keyboard defaults.
#[derive(IntoElement)]
pub struct ConfirmDialog {
    id: SharedString,
    title: SharedString,
    message: SharedString,
    detail: Option<SharedString>,
    custom_body: Option<AnyElement>,
    confirm_label: SharedString,
    cancel_label: SharedString,
    extra_action: Option<ConfirmExtraAction>,
    width: Pixels,
    tone: ConfirmTone,
    icon: Option<IconName>,
    checkbox: Option<ConfirmCheckbox>,
    focus_handle: Option<FocusHandle>,
    open: bool,
    on_confirm: Option<OverlayAction>,
    on_cancel: Option<OverlayAction>,
}

impl ConfirmDialog {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
    ) -> Self {
        Self::new_inner(id.into(), title.into(), message.into())
    }

    #[inline(never)]
    fn new_inner(id: SharedString, title: SharedString, message: SharedString) -> Self {
        Self {
            id,
            title,
            message,
            detail: None,
            custom_body: None,
            confirm_label: SharedString::new_static("Confirm"),
            cancel_label: SharedString::new_static("Cancel"),
            extra_action: None,
            width: px(440.0),
            tone: ConfirmTone::Neutral,
            icon: None,
            checkbox: None,
            focus_handle: None,
            open: true,
            on_confirm: None,
            on_cancel: None,
        }
    }

    noinline_setters!(
        detail(impl Into<SharedString> => Into::into) -> detail_inner(SharedString) |this, v| {
            if !v.trim().is_empty() { this.detail = Some(v); }
        };
        confirm_label(impl Into<SharedString> => Into::into) -> confirm_label_inner(SharedString) |this, v| this.confirm_label = v;
        cancel_label(impl Into<SharedString> => Into::into) -> cancel_label_inner(SharedString) |this, v| this.cancel_label = v;
        on_confirm(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_confirm_rc(OverlayAction) |this, v| this.on_confirm = Some(v);
        on_cancel(impl Fn(&mut Window, &mut App) + 'static => Rc::new) -> on_cancel_rc(OverlayAction) |this, v| this.on_cancel = Some(v);
    );

    define_setters!(@val width(Pixels) => width; tone(ConfirmTone) => tone; open(bool) => open;);

    define_setters!(@opt icon(IconName) => icon; focus_handle(FocusHandle) => focus_handle;);

    pub fn custom_body(self, body: impl IntoElement) -> Self {
        self.custom_body_inner(body.into_any_element())
    }

    #[inline(never)]
    fn custom_body_inner(mut self, body: AnyElement) -> Self {
        self.custom_body = Some(body);
        self
    }

    pub fn extra_action(
        self,
        label: impl Into<SharedString>,
        variant: ButtonVariant,
        debug_selector: Option<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.extra_action_inner(label.into(), variant, debug_selector, Rc::new(on_click))
    }

    #[inline(never)]
    fn extra_action_inner(
        mut self,
        label: SharedString,
        variant: ButtonVariant,
        debug_selector: Option<SharedString>,
        on_click: OverlayAction,
    ) -> Self {
        self.extra_action = Some(ConfirmExtraAction {
            label,
            variant,
            debug_selector,
            on_click,
        });

        self
    }

    pub fn destructive(mut self, destructive: bool) -> Self {
        self.tone = if destructive {
            ConfirmTone::Danger
        } else {
            ConfirmTone::Neutral
        };
        self
    }

    pub fn checkbox(
        self,
        label: impl Into<SharedString>,
        checked: bool,
        on_toggle: impl Fn(&bool, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.checkbox_inner(label.into(), checked, Rc::new(on_toggle))
    }

    #[inline(never)]
    fn checkbox_inner(
        mut self,
        label: SharedString,
        checked: bool,
        on_toggle: CheckboxHandler,
    ) -> Self {
        self.checkbox = Some(ConfirmCheckbox {
            label,
            checked,
            on_toggle,
        });
        self
    }
}

impl RenderOnce for ConfirmDialog {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let on_cancel_modal = self.on_cancel.as_ref().map(Rc::clone);
        let base_confirm = Button::new((self.id.clone(), 11usize), self.confirm_label);

        // Destructive dialogs default Enter to Cancel so pressing Enter cannot delete data by mistake.
        let (on_enter_handler, mut confirm_btn, header_badge) = match self.tone {
            ConfirmTone::Danger => (
                self.on_cancel.as_ref().map(Rc::clone),
                base_confirm.danger(),
                Some((
                    self.icon.unwrap_or(IconName::CircleAlert),
                    theme.danger_soft,
                    theme.danger,
                )),
            ),
            ConfirmTone::Warning => (
                self.on_confirm.as_ref().map(Rc::clone),
                base_confirm.warning(),
                Some((
                    self.icon.unwrap_or(IconName::TriangleAlert),
                    theme.warn_soft,
                    theme.warn,
                )),
            ),
            ConfirmTone::Neutral => (
                self.on_confirm.as_ref().map(Rc::clone),
                base_confirm.primary(),
                self.icon.map(|i| (i, theme.accent_soft, theme.accent)),
            ),
        };

        let mut cancel_btn = Button::new((self.id.clone(), 10usize), self.cancel_label).secondary();

        if let Some(cancel) = self.on_cancel {
            cancel_btn = cancel_btn.on_click(move |_, window, cx| cancel(window, cx));
        }

        if let Some(confirm) = self.on_confirm {
            confirm_btn = confirm_btn.on_click(move |_, window, cx| confirm(window, cx));
        }

        let (cancel_id, confirm_id, cb_id, tone_id) = (
            self.id.clone(),
            self.id.clone(),
            self.id.clone(),
            self.id.clone(),
        );

        let cancel_slot = div()
            .debug_selector(move || format!("confirm-cancel:{cancel_id}"))
            .rounded_full()
            .when(self.tone == ConfirmTone::Danger, |s| {
                s.p(px(1.5)).border_1().border_color(theme.accent_border)
            })
            .child(cancel_btn);

        let confirm_slot = div()
            .debug_selector(move || format!("confirm-ok:{confirm_id}"))
            .child(confirm_btn);

        let mut body = v_stack(10.0)
            .child(text_el(13.0, theme.fg_secondary, self.message).line_height(px(19.0)));

        if let Some(detail) = self.detail {
            let is_warn = self.tone == ConfirmTone::Warning;

            let (border, bg) = if is_warn {
                (theme.warn.opacity(0.30), theme.warn_soft)
            } else {
                (theme.border_subtle, theme.bg_control)
            };

            body = body.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.0))
                    .w_full()
                    .pad_xy(10.0, 8.0)
                    .surface(8.0, border, bg)
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.fg_primary)
                    .when(is_warn, |d| {
                        d.child(
                            div().mt(px(1.5)).flex_shrink_0().child(
                                Icon::new(IconName::TriangleAlert)
                                    .size(px(13.5))
                                    .color(theme.warn),
                            ),
                        )
                    })
                    .child(div().flex_min_w_0().child(detail)),
            );
        }

        if let Some(custom_body) = self.custom_body {
            body = body.child(custom_body);
        }

        if let Some(cb) = self.checkbox {
            let on_toggle = cb.on_toggle;

            body = body.child(
                div()
                    .debug_selector(move || format!("confirm-checkbox:{cb_id}"))
                    .pt(px(2.0))
                    .child(
                        Checkbox::new((self.id.clone(), 12usize), cb.checked)
                            .label(cb.label)
                            .on_toggle(move |checked, window, cx| on_toggle(checked, window, cx)),
                    ),
            );
        }

        let footer = if let Some(extra) = self.extra_action {
            let on_extra = extra.on_click;

            let mut extra_btn = Button::new((self.id.clone(), 13usize), extra.label)
                .variant(extra.variant)
                .on_click(move |_, window, cx| on_extra(window, cx));

            if let Some(sel) = extra.debug_selector {
                extra_btn = extra_btn.debug_selector(move || sel.to_string());
            }

            ModalFooter::with_extra(cancel_slot, extra_btn, confirm_slot)
        } else {
            ModalFooter::new(cancel_slot, confirm_slot)
        };

        let mut modal = ModalDialog::new(self.id)
            .width(self.width)
            .open(self.open)
            .priority(OVERLAY_PRIORITY_CONFIRM)
            .title(self.title)
            .body(body)
            .footer(footer);

        if let Some((icon_name, bg, fg)) = header_badge {
            modal = modal.header_icon(
                h_between()
                    .debug_selector(move || format!("confirm-tone-icon:{tone_id}"))
                    .justify_center()
                    .flex_shrink_0()
                    .size(px(32.0))
                    .rounded(px(9.0))
                    .bg(bg)
                    .child(Icon::new(icon_name).size(px(16.0)).color(fg)),
            );
        }

        if let Some(handle) = self.focus_handle {
            modal = modal.focus_handle(handle);
        }

        if let Some(cancel) = on_cancel_modal {
            modal = modal.on_close(move |window, cx| cancel(window, cx));
        }

        if let Some(enter) = on_enter_handler {
            modal = modal.on_enter(move |window, cx| enter(window, cx));
        }

        modal
    }
}
