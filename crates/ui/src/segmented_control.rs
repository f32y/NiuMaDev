use std::panic::Location;
use std::rc::Rc;
use std::time::Instant;

use gpui::{
    AlignItems, AnyElement, App, AvailableSpace, Bounds, BoxShadow, Corners, CursorStyle, Display,
    Edges, Element, ElementId, FontWeight, GlobalElementId, Hsla, InspectorElementId,
    InteractiveElement, IntoElement, LayoutId, ParentElement, Pixels, RenderOnce, SharedString,
    Size, SpringState, StatefulInteractiveElement, Style, Styled, Window, div, point, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::motion::SEGMENT_SPRING;
use crate::styled_ext::{DISABLED_OPACITY, Disableable, center_box};
use crate::theme::ActiveTheme;
use crate::tooltip::tooltip_text;

const SEGMENT_EPSILON_PX: f32 = 0.25;

type SelectHandler = Rc<dyn Fn(&usize, &mut Window, &mut App)>;

#[derive(Clone, Debug)]
pub struct SegmentOption {
    pub label: Option<SharedString>,
    pub icon: Option<IconName>,
    pub tooltip: Option<SharedString>,
}

impl SegmentOption {
    pub fn text(label: impl Into<SharedString>) -> Self {
        Self {
            label: Some(label.into()),
            icon: None,
            tooltip: None,
        }
    }

    pub fn icon(icon: IconName) -> Self {
        Self {
            label: None,
            icon: Some(icon),
            tooltip: None,
        }
    }

    pub fn with_icon(icon: IconName, label: impl Into<SharedString>) -> Self {
        Self {
            label: Some(label.into()),
            icon: Some(icon),
            tooltip: None,
        }
    }

    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }
}

/// Capsule segmented radio control with a spring-animated sliding pill indicator.
#[derive(IntoElement)]
pub struct SegmentedControl {
    id: SharedString,
    options: Vec<SegmentOption>,
    selected_index: usize,
    compact: bool,
    disabled: bool,
    on_select: Option<SelectHandler>,
}

impl SegmentedControl {
    pub fn new(
        id: impl Into<SharedString>,
        options: Vec<SegmentOption>,
        selected_index: usize,
    ) -> Self {
        Self {
            id: id.into(),
            options,
            selected_index,
            compact: false,
            disabled: false,
            on_select: None,
        }
    }

    /// Builds a `SegmentedControl` backed by a slice of `(value, label)` pairs without manual
    /// forward/reverse index matching at each call site.
    pub fn for_value<T: Copy + PartialEq + 'static>(
        id: impl Into<SharedString>,
        items: &[(T, SharedString)],
        current: T,
        on_change: impl Fn(T, &mut Window, &mut App) + 'static,
    ) -> Self {
        let selected = items
            .iter()
            .position(|(value, _)| *value == current)
            .unwrap_or(0);

        let options: Vec<SegmentOption> = items
            .iter()
            .map(|(_, label)| SegmentOption::text(label.clone()))
            .collect();
        let values: Vec<T> = items.iter().map(|(value, _)| *value).collect();

        Self::new(id, options, selected).on_select(move |&index, window, cx| {
            if let Some(&value) = values.get(index)
                && value != current
            {
                on_change(value, window, cx);
            }
        })
    }

    pub fn compact(mut self, compact: bool) -> Self {
        self.compact = compact;
        self
    }

    pub fn on_select(mut self, handler: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(handler));
        self
    }
}

impl Disableable for SegmentedControl {
    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for SegmentedControl {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let track_height = if self.compact { px(26.0) } else { px(32.0) };
        let item_height = if self.compact { px(22.0) } else { px(28.0) };
        let font_size = if self.compact { px(11.5) } else { px(13.0) };
        let icon_size = if self.compact { px(12.5) } else { px(14.0) };
        let mut children = Vec::with_capacity(self.options.len());

        for (index, option) in self.options.into_iter().enumerate() {
            let is_selected = index == self.selected_index;
            let icon_only = option.label.is_none();

            let pad_x = match (self.compact, icon_only) {
                (true, true) => px(8.0),
                (true, false) => px(9.0),
                (false, true) => px(10.0),
                (false, false) => px(12.0),
            };

            let fg = if is_selected {
                theme.fg_primary
            } else {
                theme.fg_secondary
            };

            let hover_fg = theme.fg_primary;
            let item_debug_id = self.id.clone();

            let mut item = div()
                .id((self.id.clone(), index))
                .debug_selector(move || format!("segmented-item:{item_debug_id}:{index}"))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(5.0))
                .h(item_height)
                .px(pad_x)
                .rounded_full()
                .border_1()
                .border_color(Hsla::transparent_black())
                .text_size(font_size)
                .whitespace_nowrap()
                .text_color(fg);

            if self.disabled {
                item = item.cursor(CursorStyle::OperationNotAllowed);
            } else {
                item = item.cursor_pointer();
                if !is_selected {
                    item = item.hover(move |s| s.text_color(hover_fg));
                }
            }

            if let Some(tip) = option.tooltip {
                item = item.tooltip(tooltip_text(tip));
            }
            if let Some(icon) = option.icon {
                item = item.child(Icon::new(icon).size(icon_size).color(fg));
            }

            if let Some(label) = option.label {
                if is_selected {
                    item = item.child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .child(label),
                    );
                } else {
                    // Reserve the active MEDIUM advance width so toggling options never shifts layout.
                    item = item.child(
                        center_box()
                            .relative()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .whitespace_nowrap()
                                    .text_color(Hsla::transparent_black())
                                    .child(label.clone()),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .font_weight(FontWeight::NORMAL)
                                    .whitespace_nowrap()
                                    .child(label),
                            ),
                    );
                }
            }

            if !self.disabled
                && let Some(handler) = self.on_select.as_ref().map(Rc::clone)
            {
                item = item.on_click(move |_event, window, cx| {
                    cx.stop_propagation();
                    handler(&index, window, cx);
                });
            }

            children.push(item.into_any_element());
        }

        let debug_id = self.id.clone();

        let track = SegmentedTrackElement {
            id: ElementId::from(self.id),
            debug_id,
            selected_index: self.selected_index,
            track_height,
            track_bg: theme.bg_control,
            pill_bg: theme.bg_control_active,
            pill_border: theme.border_strong,
            pill_shadow: theme.shadow_pill.clone(),
            children,
        };

        if self.disabled {
            div()
                .opacity(DISABLED_OPACITY)
                .child(track)
                .into_any_element()
        } else {
            track.into_any_element()
        }
    }
}

struct SegmentedSpringState {
    x_spring: SpringState,
    w_spring: SpringState,
    selected_index: usize,
    animating: bool,
    updated_at: Instant,
}

struct SegmentedLayoutState {
    style: Style,
    child_layout_ids: Vec<LayoutId>,
}

struct SegmentedPrepaintState {
    pill: Option<AnyElement>,
}

struct SegmentedTrackElement {
    id: ElementId,
    debug_id: SharedString,
    selected_index: usize,
    track_height: Pixels,
    track_bg: Hsla,
    pill_bg: Hsla,
    pill_border: Hsla,
    pill_shadow: Vec<BoxShadow>,
    children: Vec<AnyElement>,
}

impl Element for SegmentedTrackElement {
    type RequestLayoutState = SegmentedLayoutState;

    type PrepaintState = SegmentedPrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut child_layout_ids = Vec::with_capacity(self.children.len());

        for child in &mut self.children {
            child_layout_ids.push(child.request_layout(window, cx));
        }

        let style = Style {
            display: Display::Flex,
            align_items: Some(AlignItems::Center),
            gap: Size::new(px(2.0).into(), px(2.0).into()),
            size: Size {
                height: self.track_height.into(),
                ..Size::auto()
            },
            padding: Edges::all(px(2.0).into()),
            flex_shrink: 0.0,
            corner_radii: Corners {
                top_left: px(9999.0).into(),
                top_right: px(9999.0).into(),
                bottom_right: px(9999.0).into(),
                bottom_left: px(9999.0).into(),
            },
            background: Some(self.track_bg.into()),
            ..Style::default()
        };
        let layout_id = window.request_layout(style.clone(), child_layout_ids.iter().copied(), cx);

        (
            layout_id,
            SegmentedLayoutState {
                style,
                child_layout_ids,
            },
        )
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let selected_layout = layout_state
            .child_layout_ids
            .get(self.selected_index)
            .or_else(|| layout_state.child_layout_ids.first())
            .copied();

        let pill = selected_layout.map(|target_layout_id| {
            let target_bounds = window.layout_bounds(target_layout_id);
            let target_x = f32::from(target_bounds.origin.x - bounds.origin.x);
            let target_w = f32::from(target_bounds.size.width).max(1.0);
            let pill_y = target_bounds.origin.y;
            let pill_h = target_bounds.size.height;
            let selected_index = self.selected_index;

            let (current_x, current_w) = window.with_element_state(
                global_id.expect("SegmentedTrackElement requires an ElementId"),
                |prev: Option<SegmentedSpringState>, window| {
                    let now = cx.background_executor().now();

                    let mut state = prev.unwrap_or(SegmentedSpringState {
                        x_spring: SpringState {
                            position: target_x,
                            velocity: 0.0,
                        },
                        w_spring: SpringState {
                            position: target_w,
                            velocity: 0.0,
                        },
                        selected_index,
                        animating: false,
                        updated_at: now,
                    });

                    let mut just_started = false;

                    if state.selected_index != selected_index {
                        just_started = !state.animating;
                        state.selected_index = selected_index;
                        state.animating = true;
                    }

                    if cx.reduce_motion() || !state.animating {
                        state.x_spring = SpringState {
                            position: target_x,
                            velocity: 0.0,
                        };
                        state.w_spring = SpringState {
                            position: target_w,
                            velocity: 0.0,
                        };
                        state.animating = false;
                    } else {
                        // Reset elapsed on the transition frame after being idle so the analytic
                        // spring does not jump across seconds of idle time in a single step.
                        let elapsed = if just_started {
                            0.0
                        } else {
                            now.duration_since(state.updated_at).as_secs_f32()
                        };

                        state.x_spring = SEGMENT_SPRING.step(state.x_spring, target_x, elapsed);
                        state.w_spring = SEGMENT_SPRING.step(state.w_spring, target_w, elapsed);
                        let x_done =
                            SEGMENT_SPRING.is_settled(state.x_spring, target_x, SEGMENT_EPSILON_PX);
                        let w_done =
                            SEGMENT_SPRING.is_settled(state.w_spring, target_w, SEGMENT_EPSILON_PX);

                        if x_done && w_done {
                            state.x_spring = SpringState {
                                position: target_x,
                                velocity: 0.0,
                            };
                            state.w_spring = SpringState {
                                position: target_w,
                                velocity: 0.0,
                            };
                            state.animating = false;
                        } else {
                            window.request_animation_frame();
                        }
                    }

                    state.updated_at = now;
                    let coords = (state.x_spring.position, state.w_spring.position.max(1.0));
                    (coords, state)
                },
            );

            let debug_id = self.debug_id.clone();

            let mut pill_el = div()
                .debug_selector(move || format!("segmented-pill:{debug_id}"))
                .w(px(current_w))
                .h(pill_h)
                .rounded_full()
                .border_1()
                .border_color(self.pill_border)
                .bg(self.pill_bg)
                .shadow(self.pill_shadow.clone())
                .into_any_element();

            let pill_origin = point(bounds.origin.x + px(current_x), pill_y);

            pill_el.prepaint_as_root(
                pill_origin,
                Size::new(
                    AvailableSpace::Definite(px(current_w)),
                    AvailableSpace::Definite(pill_h),
                ),
                window,
                cx,
            );

            pill_el
        });

        for child in &mut self.children {
            child.prepaint(window, cx);
        }

        SegmentedPrepaintState { pill }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout_state: &mut Self::RequestLayoutState,
        prepaint_state: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        layout_state.style.paint(bounds, window, cx, |window, cx| {
            if let Some(pill) = prepaint_state.pill.as_mut() {
                pill.paint(window, cx);
            }
            for child in &mut self.children {
                child.paint(window, cx);
            }
        });
    }
}
