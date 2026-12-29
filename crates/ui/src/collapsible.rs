use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::f32::consts::FRAC_PI_2;
use std::panic::Location;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnimationExt, AnimationPhase, AnyElement, App, Bounds, ClickEvent, ContentMask, Context,
    Display, Element, ElementId, FlexDirection, FontWeight, GlobalElementId, Hsla,
    InspectorElementId, InteractiveElement, IntoElement, LayoutId, Overflow, ParentElement, Pixels,
    RenderOnce, SharedString, SpringAnimation, SpringConfig, SpringState,
    StatefulInteractiveElement, Style, Styled, Transformation, Window, div, point, px, radians,
    relative, svg,
};
use rustc_hash::FxHashMap;

use crate::assets::IconName;
use crate::styled_ext::{h_stack, v_flex};
use crate::theme::ActiveTheme;

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

type HeightChangeHandler = Box<dyn FnOnce(Pixels, &mut Window, &mut App) + 'static>;

/// Critically damped physical spring curves shared across transcript and plan collapsibles.
pub struct CollapsibleMotion;

impl CollapsibleMotion {
    /// Snappy critically damped spring for expanding disclosure bodies (~130ms).
    pub const EXPAND_SPRING: SpringConfig = SpringConfig::new(1150.0, 67.8, 1.0);

    /// Crisp critically damped spring for collapsing disclosure bodies (~100ms).
    pub const COLLAPSE_SPRING: SpringConfig = SpringConfig::new(1650.0, 81.2, 1.0);

    /// Tactile critically damped spring for rotating disclosure chevrons (`0deg <-> 90deg`).
    pub const CHEVRON_SPRING: SpringConfig = SpringConfig::new(1400.0, 74.8, 1.0);

    /// Settling tolerance for spring progress (`0.0..=1.0`).
    pub const EPSILON: f32 = 0.01;

    /// Subtle upward offset faded out as a collapsible body enters (`-4px -> 0px`).
    pub const SLIDE_OFFSET_Y_PX: f32 = -4.0;

    /// Time to keep a collapsing subtree mounted before unmounting at zero height.
    /// Set slightly above COLLAPSE_SPRING's ~164ms settle time at EPSILON=0.01 so tall lists
    /// finish closing without a visible jump on unmount.
    pub const EXIT_DURATION: Duration = Duration::from_millis(170);

    /// Duration after which a freshly opened item is marked settled so virtualized scroll-in
    /// does not replay its open transition.
    pub const ENTER_SETTLE_DURATION: Duration = Duration::from_millis(180);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisclosureEntry {
    open: bool,
    mounted: bool,
    animate_enter: bool,
    generation: u64,
}

/// Thread-safe snapshot of mounted disclosure keys captured for background text extraction.
#[derive(Clone, Debug, Default)]
pub struct DisclosureMountSnapshot {
    default_open: bool,
    mounted_overrides: FxHashMap<SharedString, bool>,
}

impl DisclosureMountSnapshot {
    pub fn is_empty(&self) -> bool {
        self.mounted_overrides.is_empty()
    }

    pub fn is_mounted(&self, key: &str) -> bool {
        self.mounted_overrides
            .get(key)
            .copied()
            .unwrap_or(self.default_open)
    }
}

/// Multi-key disclosure presence tracker supporting animated collapse unmount and scroll-safe
/// enter settlement for both default-closed and default-open collapsible groups.
#[derive(Clone, Debug, Default)]
pub struct AnimatedDisclosureSet {
    default_open: bool,
    entries: FxHashMap<SharedString, DisclosureEntry>,
}

impl AnimatedDisclosureSet {
    /// Creates a disclosure set where unknown keys start collapsed and unmounted.
    pub fn new() -> Self {
        Self {
            default_open: false,
            entries: FxHashMap::default(),
        }
    }

    /// Creates a disclosure set where unknown keys start expanded without replaying an enter
    /// animation when first mounted.
    pub fn default_open() -> Self {
        Self {
            default_open: true,
            entries: FxHashMap::default(),
        }
    }

    /// Captures a `Send + Sync` snapshot of which keys are currently mounted.
    pub fn mount_snapshot(&self) -> DisclosureMountSnapshot {
        let mut mounted_overrides = FxHashMap::default();

        for (key, entry) in &self.entries {
            if entry.mounted != self.default_open {
                mounted_overrides.insert(key.clone(), entry.mounted);
            }
        }

        DisclosureMountSnapshot {
            default_open: self.default_open,
            mounted_overrides,
        }
    }

    /// Returns whether no explicit per-key disclosure overrides are currently stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over explicit keys whose logical state is currently open.
    pub fn open_keys(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter_map(|(key, entry)| entry.open.then_some(key.as_ref()))
    }

    /// Returns the logical open state (`true` immediately on open, `false` immediately on close).
    pub fn is_open(&self, key: &str) -> bool {
        self.entries
            .get(key)
            .map_or(self.default_open, |entry| entry.open)
    }

    /// Returns whether the collapsible subtree should currently be mounted (open or exiting).
    pub fn is_mounted(&self, key: &str) -> bool {
        self.entries
            .get(key)
            .map_or(self.default_open, |entry| entry.mounted)
    }

    /// Returns whether a freshly mounted `CollapsibleReveal` for `key` should begin settled open.
    /// Freshly user-opened entries return `false` so they glide from `0 -> 1`, while settled or
    /// default-open entries return `true` so virtualized list scrolling never replays enter motion.
    pub fn initial_open(&self, key: &str) -> bool {
        self.entries
            .get(key)
            .map_or(self.default_open, |entry| !entry.animate_enter)
    }

    /// Toggles `key`, animating open/close and unmounting after [`CollapsibleMotion::EXIT_DURATION`].
    /// Returns the new logical open state.
    pub fn toggle<E: 'static>(
        &mut self,
        key: SharedString,
        accessor: fn(&mut E) -> &mut Self,
        on_unmount: fn(&mut E, &SharedString, &mut Context<E>),
        cx: &mut Context<E>,
    ) -> bool {
        let next_open = !self.is_open(&key);
        self.set_open(key, next_open, accessor, on_unmount, cx);
        next_open
    }

    /// Opens `key` with an enter transition unless it is already mounted or `reduce_motion` is on.
    pub fn open<E: 'static>(
        &mut self,
        key: SharedString,
        accessor: fn(&mut E) -> &mut Self,
        on_unmount: fn(&mut E, &SharedString, &mut Context<E>),
        cx: &mut Context<E>,
    ) {
        self.set_open(key, true, accessor, on_unmount, cx);
    }

    /// Marks `key` open immediately without playing a nested enter transition.
    pub fn open_immediately(&mut self, key: SharedString) {
        if self.default_open {
            self.entries.remove(&key);
        } else {
            match self.entries.entry(key) {
                Entry::Occupied(mut occupied) => {
                    let entry = occupied.get_mut();
                    entry.open = true;
                    entry.mounted = true;
                    entry.animate_enter = false;
                    entry.generation = entry.generation.wrapping_add(1);
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(DisclosureEntry {
                        open: true,
                        mounted: true,
                        animate_enter: false,
                        generation: 1,
                    });
                }
            }
        }
    }

    /// Transitions `key` to closed, unmounting immediately under `reduce_motion` or after the exit
    /// animation completes.
    pub fn close<E: 'static>(
        &mut self,
        key: SharedString,
        accessor: fn(&mut E) -> &mut Self,
        on_unmount: fn(&mut E, &SharedString, &mut Context<E>),
        cx: &mut Context<E>,
    ) {
        self.set_open(key, false, accessor, on_unmount, cx);
    }

    /// Transitions `key` to `target_open`, handling mid-flight reversals, unmount timers, and
    /// `reduce_motion`.
    pub fn set_open<E: 'static>(
        &mut self,
        key: SharedString,
        target_open: bool,
        accessor: fn(&mut E) -> &mut Self,
        on_unmount: fn(&mut E, &SharedString, &mut Context<E>),
        cx: &mut Context<E>,
    ) {
        let (was_mounted, next_generation) = self
            .entries
            .get(&key)
            .map_or((self.default_open, 1), |entry| {
                (entry.mounted, entry.generation.wrapping_add(1))
            });

        if target_open {
            let animate_enter = !was_mounted && !cx.reduce_motion();

            if self.default_open && !animate_enter {
                self.entries.remove(&key);
                return;
            }

            self.entries.insert(
                key.clone(),
                DisclosureEntry {
                    open: true,
                    mounted: true,
                    animate_enter,
                    generation: next_generation,
                },
            );

            if animate_enter {
                cx.spawn(async move |entity, cx| {
                    cx.background_executor()
                        .timer(CollapsibleMotion::ENTER_SETTLE_DURATION)
                        .await;

                    let _ = entity.update(cx, |this, _cx| {
                        let set = accessor(this);

                        if let Entry::Occupied(mut occupied) = set.entries.entry(key)
                            && occupied.get().generation == next_generation
                            && occupied.get().open
                        {
                            if set.default_open {
                                occupied.remove();
                            } else {
                                occupied.get_mut().animate_enter = false;
                            }
                        }
                    });
                })
                .detach();
            }

            return;
        }

        if !was_mounted || cx.reduce_motion() {
            if self.default_open {
                self.entries.insert(
                    key,
                    DisclosureEntry {
                        open: false,
                        mounted: false,
                        animate_enter: false,
                        generation: next_generation,
                    },
                );
            } else {
                self.entries.remove(&key);
            }

            return;
        }

        self.entries.insert(
            key.clone(),
            DisclosureEntry {
                open: false,
                mounted: true,
                animate_enter: false,
                generation: next_generation,
            },
        );

        cx.spawn(async move |entity, cx| {
            cx.background_executor()
                .timer(CollapsibleMotion::EXIT_DURATION)
                .await;

            let _ = entity.update(cx, |this, cx| {
                let set = accessor(this);

                let should_unmount = match set.entries.entry(key.clone()) {
                    Entry::Occupied(mut occupied)
                        if occupied.get().generation == next_generation && !occupied.get().open =>
                    {
                        if set.default_open {
                            occupied.get_mut().mounted = false;
                        } else {
                            occupied.remove();
                        }

                        true
                    }
                    _ => false,
                };

                if should_unmount {
                    on_unmount(this, &key, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Immediately resets `key` to closed and unmounted without running an exit transition.
    pub fn close_immediately(&mut self, key: &str) {
        if self.default_open {
            match self.entries.entry(SharedString::from(key.to_owned())) {
                Entry::Occupied(mut occupied) => {
                    let entry = occupied.get_mut();
                    entry.open = false;
                    entry.mounted = false;
                    entry.animate_enter = false;
                    entry.generation = entry.generation.wrapping_add(1);
                }
                Entry::Vacant(vacant) => {
                    vacant.insert(DisclosureEntry {
                        open: false,
                        mounted: false,
                        animate_enter: false,
                        generation: 1,
                    });
                }
            }
        } else {
            self.entries.remove(key);
        }
    }

    /// Retains only tracked disclosure entries whose keys satisfy `predicate`.
    pub fn retain(&mut self, mut predicate: impl FnMut(&SharedString) -> bool) {
        self.entries.retain(|key, _| predicate(key));
    }

    /// Clears all tracked disclosure states back to their default state.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Renders a single `ChevronRight` SVG that smoothly rotates clockwise from `0deg` (closed) to
/// `90deg` (open) on a critically damped spring, snapping instantly under `reduce_motion`.
pub fn render_rotating_chevron(
    id: impl Into<ElementId>,
    open: bool,
    size: Pixels,
    color: Hsla,
) -> AnyElement {
    let target = if open { 1.0 } else { 0.0 };

    svg()
        .path(IconName::ChevronRight.path())
        .size(size)
        .flex_shrink_0()
        .text_color(color)
        .with_spring(
            id,
            SpringAnimation::new(CollapsibleMotion::CHEVRON_SPRING)
                .to(AnimationPhase(target))
                .with_epsilon(CollapsibleMotion::EPSILON),
            |icon, phase: AnimationPhase| {
                let angle = phase.0.clamp(0.0, 1.0) * FRAC_PI_2;
                icon.with_transformation(Transformation::rotate(radians(angle)))
            },
        )
        .into_any_element()
}

struct CollapsibleRevealState {
    spring: SpringState,
    target: f32,
    updated_at: Instant,
    measured_height: Rc<Cell<Option<Pixels>>>,
}

/// Spring-driven vertical height clip, opacity fade, and subtle slide container for collapsible
/// transcript sections. Passes through with `height: auto` and zero clipping once settled open.
pub struct CollapsibleReveal {
    id: ElementId,
    open: bool,
    initial_open: bool,
    child: Option<AnyElement>,
    on_height_change: Option<HeightChangeHandler>,
}

impl CollapsibleReveal {
    pub fn new(id: impl Into<ElementId>, open: bool, child: impl IntoElement) -> Self {
        Self {
            id: id.into(),
            open,
            initial_open: false,
            child: Some(child.into_any_element()),
            on_height_change: None,
        }
    }

    /// Sets whether a freshly mounted reveal element starts settled open (`true`) or collapsed at
    /// zero height (`false`).
    pub fn initial_open(mut self, initial_open: bool) -> Self {
        self.initial_open = initial_open;
        self
    }

    /// Invoked during `prepaint` with the reveal container's current animated pixel height.
    pub fn on_height_change(
        mut self,
        handler: impl FnOnce(Pixels, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_height_change = Some(Box::new(handler));
        self
    }
}

pub struct CollapsibleRevealLayoutState {
    child_layout_id: LayoutId,
    child: AnyElement,
    measured_height: Rc<Cell<Option<Pixels>>>,
    progress: f32,
    settled_open: bool,
    on_height_change: Option<HeightChangeHandler>,
}

impl Element for CollapsibleReveal {
    type RequestLayoutState = CollapsibleRevealLayoutState;

    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let open = self.open;
        let initial_open = self.initial_open;
        let reduce_motion = cx.reduce_motion();

        let (progress, done, measured_height_cell, known_height) = window.with_element_state(
            global_id.expect("CollapsibleReveal requires an ElementId"),
            |state: Option<CollapsibleRevealState>, _window| {
                let now = cx.background_executor().now();
                let target = if open { 1.0 } else { 0.0 };
                let initial = if initial_open { 1.0 } else { 0.0 };

                let mut state = state.unwrap_or_else(|| CollapsibleRevealState {
                    spring: SpringState {
                        position: initial,
                        velocity: 0.0,
                    },
                    target,
                    updated_at: now,
                    measured_height: Rc::new(Cell::new(None)),
                });
                let elapsed = now.duration_since(state.updated_at).as_secs_f32();

                let config = if open {
                    CollapsibleMotion::EXPAND_SPRING
                } else {
                    CollapsibleMotion::COLLAPSE_SPRING
                };

                if reduce_motion {
                    state.spring = SpringState {
                        position: target,
                        velocity: 0.0,
                    };
                } else if elapsed > 0.0 {
                    // Advance toward the previous target first so idle time before a toggle
                    // doesn't instantaneously jump the spring to the newly flipped target.
                    state.spring = config.step(state.spring, state.target, elapsed);
                }

                state.target = target;
                state.updated_at = now;

                let done = if reduce_motion {
                    true
                } else {
                    let settled =
                        config.is_settled(state.spring, target, CollapsibleMotion::EPSILON);

                    if settled {
                        state.spring = SpringState {
                            position: target,
                            velocity: 0.0,
                        };
                    }

                    settled
                };

                let progress = state.spring.position.clamp(0.0, 1.0);
                let cell = Rc::clone(&state.measured_height);
                let known_height = cell.get();
                ((progress, done, cell, known_height), state)
            },
        );

        if !done {
            window.request_animation_frame();
        }

        let settled_open = done && open;
        let inner = self
            .child
            .take()
            .expect("CollapsibleReveal child should exist during layout");

        let mut child_element = if settled_open {
            inner
        } else {
            v_flex()
                .w_full()
                .flex_shrink_0()
                .child(inner)
                .into_any_element()
        };

        let child_layout_id = child_element.request_layout(window, cx);

        let mut style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            ..Style::default()
        };
        style.size.width = relative(1.0).into();

        if !settled_open {
            let height = known_height.map_or(px(0.0), |natural| natural * progress);
            style.size.height = height.into();
            style.overflow.y = Overflow::Hidden;
        }

        let layout_id = window.request_layout(style, [child_layout_id], cx);

        (
            layout_id,
            CollapsibleRevealLayoutState {
                child_layout_id,
                child: child_element,
                measured_height: measured_height_cell,
                progress,
                settled_open,
                on_height_change: self.on_height_change.take(),
            },
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let natural_height = window
            .layout_bounds(layout.child_layout_id)
            .size
            .height
            .max(px(0.0));
        layout.measured_height.set(Some(natural_height));

        if let Some(callback) = layout.on_height_change.take() {
            let effective_height = if layout.settled_open {
                natural_height
            } else {
                bounds.size.height.max(px(0.0))
            };

            callback(effective_height, window, cx);
        }

        if layout.settled_open {
            layout.child.prepaint(window, cx);
        } else {
            window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
                layout.child.prepaint(window, cx);
            });
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if layout.settled_open {
            layout.child.paint(window, cx);
            return;
        }

        let opacity = layout.progress.clamp(0.0, 1.0);

        if opacity <= 0.001 || bounds.size.height <= px(0.5) {
            return;
        }

        let slide_y = px(CollapsibleMotion::SLIDE_OFFSET_Y_PX * (1.0 - opacity));
        let pivot = point(bounds.origin.x, bounds.origin.y);

        window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
            window.with_paint_transform(
                1.0,
                pivot,
                point(px(0.0), slide_y),
                Some(opacity),
                |window| {
                    layout.child.paint(window, cx);
                },
            );
        });
    }
}

/// Minimalist collapsible section whose closed body is omitted from the element tree
/// so collapsed thought/tool/diff subtrees do not inflate layout or memory.
#[derive(IntoElement)]
pub struct Collapsible {
    id: ElementId,
    summary: SharedString,
    open: bool,
    body: Option<AnyElement>,
    on_toggle: Option<ClickHandler>,
}

impl Collapsible {
    pub fn new(id: impl Into<ElementId>, summary: impl Into<SharedString>, open: bool) -> Self {
        Self {
            id: id.into(),
            summary: summary.into(),
            open,
            body: None,
            on_toggle: None,
        }
    }

    pub fn body(mut self, body: impl IntoElement) -> Self {
        if self.open {
            self.body = Some(body.into_any_element());
        }
        self
    }

    pub fn on_toggle(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Collapsible {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let hover_fg = theme.fg_primary;
        let chevron_id = (self.id.clone(), "chevron");

        let mut header = h_stack(5.0)
            .id(self.id)
            .py(px(4.0))
            .text_size(px(12.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.fg_muted)
            .cursor_pointer()
            .hover(move |s| s.text_color(hover_fg))
            .child(self.summary)
            .child(render_rotating_chevron(
                chevron_id,
                self.open,
                px(13.0),
                theme.fg_muted,
            ));

        if let Some(handler) = self.on_toggle {
            header = header.on_click(move |event, window, cx| handler(event, window, cx));
        }

        let mut container = v_flex().w_full().child(header);

        if self.open
            && let Some(body) = self.body
        {
            container = container.child(div().pt(px(6.0)).child(body));
        }

        container
    }
}
