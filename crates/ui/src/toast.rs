use std::cmp::Reverse;
use std::collections::VecDeque;
use std::time::Duration;

use gpui::{
    App, Context, Entity, FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement,
    Pixels, RenderOnce, SharedString, Styled, Window, deferred, div, px,
};

use crate::assets::IconName;
use crate::icon::Icon;
use crate::overlay_host::OVERLAY_PRIORITY_TOAST;
use crate::overlay_transition::{OverlayMotion, overlay_surface_transition};
use crate::popover_menu::popover_surface_div;
use crate::theme::ActiveTheme;

pub const MAX_TOASTS: usize = 5;
pub const DEFAULT_TOAST_DURATION_MS: u64 = 3600;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ToastTone {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToastEntry {
    pub id: u64,
    pub tone: ToastTone,
    pub title: SharedString,
    pub description: Option<SharedString>,
}

/// Bounded queue of transient toast notifications with automatic timed dismissal.
pub struct ToastQueue {
    next_id: u64,
    entries: VecDeque<ToastEntry>,
    exiting: Vec<ToastEntry>,
}

impl Default for ToastQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastQueue {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            entries: VecDeque::new(),
            exiting: Vec::new(),
        }
    }

    pub fn entries(&self) -> &VecDeque<ToastEntry> {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns whether any active or exiting toast is currently visible.
    pub fn has_visible_entries(&self) -> bool {
        !self.entries.is_empty() || !self.exiting.is_empty()
    }

    pub fn push(
        &mut self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        description: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_with_duration(
            tone,
            title,
            description,
            Duration::from_millis(DEFAULT_TOAST_DURATION_MS),
            cx,
        )
    }

    pub fn push_with_duration(
        &mut self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        description: Option<SharedString>,
        duration: Duration,
        cx: &mut Context<Self>,
    ) -> u64 {
        let id = self.next_id;

        self.next_id += 1;

        if self.entries.len() >= MAX_TOASTS {
            self.entries.pop_front();
        }

        self.entries.push_back(ToastEntry {
            id,
            tone,
            title: title.into(),
            description,
        });

        cx.notify();

        if !duration.is_zero() {
            cx.spawn(async move |queue, cx| {
                cx.background_executor().timer(duration).await;

                let _ = queue.update(cx, |this, cx| {
                    this.dismiss(id, cx);
                });
            })
            .detach();
        }

        id
    }

    pub fn dismiss(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(pos) = self.entries.iter().position(|entry| entry.id == id) else {
            return;
        };

        let Some(removed) = self.entries.remove(pos) else {
            return;
        };

        if !cx.reduce_motion() {
            self.exiting.push(removed);

            cx.spawn(async move |queue, cx| {
                cx.background_executor()
                    .timer(OverlayMotion::TOAST_EXIT_DURATION)
                    .await;

                let _ = queue.update(cx, |this, cx| {
                    let before = this.exiting.len();

                    this.exiting.retain(|entry| entry.id != id);

                    if this.exiting.len() != before {
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        cx.notify();
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if !self.entries.is_empty() || !self.exiting.is_empty() {
            self.entries.clear();
            self.exiting.clear();

            cx.notify();
        }
    }
}

/// Non-blocking top-right toast stack rendered above regular window panes.
#[derive(IntoElement)]
pub struct ToastViewport {
    queue: Entity<ToastQueue>,
    top_offset: Pixels,
}

impl ToastViewport {
    pub fn new(queue: Entity<ToastQueue>) -> Self {
        Self {
            queue,
            top_offset: px(20.0),
        }
    }

    pub fn top_offset(mut self, offset: Pixels) -> Self {
        self.top_offset = offset;

        self
    }
}

impl RenderOnce for ToastViewport {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut items: Vec<(ToastEntry, bool)> = {
            let queue = self.queue.read(cx);

            if !queue.has_visible_entries() {
                return div().into_any_element();
            }

            let mut list: Vec<(ToastEntry, bool)> =
                Vec::with_capacity(queue.entries.len() + queue.exiting.len());

            list.extend(queue.entries.iter().cloned().map(|entry| (entry, true)));
            list.extend(queue.exiting.iter().cloned().map(|entry| (entry, false)));

            list
        };

        items.sort_by_key(|(entry, _)| Reverse(entry.id));

        let theme = cx.theme();

        let mut stack = div()
            .debug_selector(|| "toast-viewport".to_string())
            .absolute()
            .right(px(20.0))
            .top(self.top_offset)
            .flex()
            .flex_col()
            .gap(px(8.0))
            .w(px(336.0))
            .max_w_full();

        for (entry, is_open) in items {
            let (icon_name, accent_color) = match entry.tone {
                ToastTone::Info => (IconName::Info, theme.accent),
                ToastTone::Success => (IconName::CircleCheck, theme.ok),
                ToastTone::Warning => (IconName::TriangleAlert, theme.warn),
                ToastTone::Error => (IconName::CircleAlert, theme.danger),
            };

            let queue_for_close = self.queue.clone();
            let toast_id = entry.id;

            let mut text_col = div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .child(entry.title),
                );

            if let Some(description) = entry.description {
                text_col = text_col.child(
                    div()
                        .text_size(px(12.0))
                        .line_height(px(16.0))
                        .text_color(theme.fg_muted)
                        .child(description),
                );
            }

            let mut card = popover_surface_div(theme)
                .flex()
                .items_start()
                .gap(px(10.0))
                .w_full()
                .px(px(14.0))
                .py(px(11.0))
                .rounded(px(12.0))
                .child(
                    div()
                        .pt(px(1.0))
                        .child(Icon::new(icon_name).size(px(15.0)).color(accent_color)),
                )
                .child(text_col)
                .child(
                    div()
                        .id(("toast-dismiss", toast_id as usize))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded_full()
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                            cx.stop_propagation();

                            queue_for_close.update(cx, |queue, cx| {
                                queue.dismiss(toast_id, cx);
                            });
                        })
                        .child(Icon::new(IconName::X).size(px(12.0)).color(theme.fg_muted)),
                );

            if is_open {
                card = card.occlude();
            }

            stack = stack.child(overlay_surface_transition(
                ("toast-motion", toast_id as usize),
                is_open,
                OverlayMotion::toast(),
                card,
            ));
        }

        deferred(stack)
            .with_priority(OVERLAY_PRIORITY_TOAST)
            .into_any_element()
    }
}
