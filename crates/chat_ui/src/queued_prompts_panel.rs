//! Independent GPUI sub-view for the queued prompts panel with drag-to-reorder, expand/collapse
//! previews, and pause/resume/steer/edit/remove actions.

use std::collections::HashSet;

use gpui::{
    AppContext, ClickEvent, Context, EventEmitter, FontWeight, InteractiveElement, IntoElement,
    MouseButton, OperatingSystem, ParentElement, Render, SharedString, StatefulInteractiveElement,
    Styled, Subscription, Window, div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{QueuePauseReason, QueuedPromptItem};
use nmd_ui::{
    ActiveTheme, Badge, DragGrip, DragPreviewPill, Icon, IconName, ScrollArea, Theme, UiTone,
    tooltip_text,
};

pub const VISIBLE_QUEUE_ROWS: usize = 4;
const EXPANDABLE_QUEUE_TEXT_CHARS: usize = 96;
const MAX_QUEUED_PREVIEW_CHARS: usize = 240;

#[derive(Clone, Debug)]
struct PreparedQueuedPrompt {
    expandable: bool,
    preview: SharedString,
}

#[derive(Clone, Debug)]
pub enum QueuedPromptsPanelEvent {
    Pause,
    Resume,
    Clear,
    Edit(String),
    Steer(String),
    Remove(String),
    Move { item_id: String, delta: isize },
    HeightChanged,
}

#[derive(Clone, Debug)]
struct DraggedQueuedPrompt {
    item_id: String,
    preview: SharedString,
    index: usize,
}

struct DraggedQueuedPreview {
    preview: SharedString,
    index: usize,
}

impl Render for DraggedQueuedPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        DragPreviewPill::new(self.preview.clone())
            .strong_accent_border()
            .max_width(px(320.0))
            .leading(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.accent)
                    .child(format!("#{}", self.index + 1)),
            )
    }
}

pub struct QueuedPromptsPanel {
    items: Vec<QueuedPromptItem>,
    prepared_items: Vec<PreparedQueuedPrompt>,
    paused_reason: Option<QueuePauseReason>,
    editing_id: Option<String>,
    running: bool,
    cancelling: bool,
    show_all: bool,
    expanded_ids: HashSet<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<QueuedPromptsPanelEvent> for QueuedPromptsPanel {}

impl QueuedPromptsPanel {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        Self {
            items: Vec::new(),
            prepared_items: Vec::new(),
            paused_reason: None,
            editing_id: None,
            running: false,
            cancelling: false,
            show_all: false,
            expanded_ids: HashSet::new(),
            _subscriptions: vec![theme_sub, locale_sub],
        }
    }

    pub fn sync(
        &mut self,
        items: Vec<QueuedPromptItem>,
        paused_reason: Option<QueuePauseReason>,
        editing_id: Option<String>,
        running: bool,
        cancelling: bool,
        cx: &mut Context<Self>,
    ) {
        let items_changed = self.items != items;

        let mut changed = items_changed
            || self.paused_reason != paused_reason
            || self.editing_id != editing_id
            || self.running != running
            || self.cancelling != cancelling;

        if !changed {
            return;
        }

        if items_changed {
            self.prepared_items = items
                .iter()
                .map(|item| PreparedQueuedPrompt {
                    expandable: is_queued_item_expandable(&item.text),
                    preview: build_queued_single_line_preview(
                        &item.text,
                        item.attachments.len(),
                        item.references.as_ref().map_or(0, Vec::len),
                    ),
                })
                .collect();
        }

        self.items = items;
        self.paused_reason = paused_reason;
        self.editing_id = editing_id;
        self.running = running;
        self.cancelling = cancelling;

        let prev_expanded_len = self.expanded_ids.len();

        self.expanded_ids
            .retain(|id| self.items.iter().any(|item| &item.id == id));

        if self.expanded_ids.len() != prev_expanded_len {
            changed = true;
        }

        if self.items.len() <= VISIBLE_QUEUE_ROWS && self.show_all {
            self.show_all = false;
        }

        if changed {
            cx.notify();
        }
    }

    pub fn reset_for_chat_switch(&mut self, cx: &mut Context<Self>) {
        if self.show_all || !self.expanded_ids.is_empty() {
            self.show_all = false;

            self.expanded_ids.clear();

            cx.notify();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn show_all(&self) -> bool {
        self.show_all
    }

    pub fn expanded_ids(&self) -> &HashSet<String> {
        &self.expanded_ids
    }

    pub fn is_expanded(&self, item_id: &str) -> bool {
        self.expanded_ids.contains(item_id)
    }

    pub fn handle_drop(&mut self, dragged_id: &str, target_idx: usize, cx: &mut Context<Self>) {
        let Some(current_from) = self.items.iter().position(|entry| entry.id == dragged_id) else {
            return;
        };

        if current_from == target_idx || target_idx >= self.items.len() {
            return;
        }

        let delta = target_idx as isize - current_from as isize;

        cx.emit(QueuedPromptsPanelEvent::Move {
            item_id: dragged_id.to_string(),
            delta,
        });
    }

    fn toggle_expanded(&mut self, item_id: String, cx: &mut Context<Self>) {
        if !self.expanded_ids.remove(&item_id) {
            self.expanded_ids.insert(item_id);
        }

        cx.emit(QueuedPromptsPanelEvent::HeightChanged);
        cx.notify();
    }
}

impl Render for QueuedPromptsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.items.is_empty() {
            return div().into_any_element();
        }

        let theme = cx.theme();
        let count = self.items.len();
        let paused_reason = self.paused_reason;
        let running = self.running;
        let cancelling = self.cancelling;
        let hover_bg = theme.bg_control_hover;

        let paused_badge = paused_reason.map(|reason| {
            let (label, tone) = match reason {
                QueuePauseReason::Cancelled => {
                    (tr!(cx, "composer.queue_paused_cancelled"), UiTone::Warn)
                }
                QueuePauseReason::Error => (tr!(cx, "composer.queue_paused_error"), UiTone::Danger),
                QueuePauseReason::Manual => {
                    (tr!(cx, "composer.queue_paused_manual"), UiTone::Neutral)
                }
            };

            Badge::new(label).tone(tone)
        });

        let mut header_actions = div().flex().items_center().gap(px(4.0)).flex_shrink_0();

        if paused_reason.is_some() {
            header_actions = header_actions.child(
                div()
                    .id("composer-resume-queue")
                    .debug_selector(|| "queued-resume".to_string())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded_full()
                    .bg(theme.accent_soft)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.accent)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                        cx.emit(QueuedPromptsPanelEvent::Resume);
                    }))
                    .child(Icon::new(IconName::Play).size(px(11.0)).color(theme.accent))
                    .child(tr!(cx, "composer.resume_queue")),
            );
        } else {
            header_actions = header_actions.child(
                div()
                    .id("composer-pause-queue")
                    .debug_selector(|| "queued-pause".to_string())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded_full()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                        cx.emit(QueuedPromptsPanelEvent::Pause);
                    }))
                    .child(tr!(cx, "composer.pause_queue")),
            );
        }

        header_actions = header_actions.child(
            div()
                .id("composer-clear-queue")
                .debug_selector(|| "queued-clear".to_string())
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(8.0))
                .rounded_full()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.fg_muted)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(|_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(QueuedPromptsPanelEvent::Clear);
                }))
                .child(tr!(cx, "composer.clear_queue")),
        );

        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .child(tr!(cx, "composer.queued_heading", count = count)),
                    )
                    .children(paused_badge),
            )
            .child(header_actions);

        let visible_count = if self.show_all {
            count
        } else {
            count.min(VISIBLE_QUEUE_ROWS)
        };

        let mut list = div().flex().flex_col().gap(px(4.0)).w_full();

        let move_up_tip = tr!(cx, "composer.move_queued_up");
        let move_down_tip = tr!(cx, "composer.move_queued_down");
        let edit_tip = tr!(cx, "composer.edit_queued");
        let remove_tip = tr!(cx, "composer.remove_queued");
        let drag_tip = tr!(cx, "composer.drag_to_reorder");
        let expand_tip = tr!(cx, "composer.expand_queued");
        let collapse_tip = tr!(cx, "composer.collapse_queued");
        let drop_accent = theme.accent;

        let steer_tip = if running {
            tr!(cx, "composer.steer_queued_interrupt")
        } else {
            tr!(cx, "composer.steer_queued")
        };

        let first_steer_tip = if running {
            tr!(
                cx,
                "composer.steer_queued_interrupt_shortcut",
                shortcut = alternate_submit_chord_label(cx.platform_info().os)
            )
        } else {
            steer_tip.clone()
        };

        for (idx, item) in self.items.iter().take(visible_count).enumerate() {
            let is_editing =
                self.editing_id.as_deref() == Some(item.id.as_str()) || item.editing == Some(true);

            let (expandable, preview_text) = match self.prepared_items.get(idx) {
                Some(prepared) => (prepared.expandable, prepared.preview.clone()),
                None => (
                    is_queued_item_expandable(&item.text),
                    build_queued_single_line_preview(
                        &item.text,
                        item.attachments.len(),
                        item.references.as_ref().map_or(0, Vec::len),
                    ),
                ),
            };

            let is_expanded = expandable && self.expanded_ids.contains(&item.id);
            let att_count = item.attachments.len();
            let ref_count = item.references.as_ref().map_or(0, Vec::len);

            let mut row_left = div().flex().items_center().gap(px(6.0)).min_w_0().flex_1();

            if count > 1 {
                let mut grip = div()
                    .id(SharedString::from(format!("queued-grip-{}", item.id)))
                    .debug_selector(move || format!("queued-drag-handle:{idx}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .size(px(14.0))
                    .child(DragGrip::new(theme.fg_muted));

                if is_editing {
                    grip = grip.opacity(0.3);
                } else {
                    grip = grip.opacity(0.65).tooltip(tooltip_text(drag_tip.clone()));
                }

                row_left = row_left.child(grip);
            }

            row_left = row_left
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(format!("#{}", idx + 1)),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(12.5))
                        .text_color(theme.fg_primary)
                        .child(preview_text.clone()),
                );

            if is_editing {
                row_left = row_left
                    .child(Badge::new(tr!(cx, "composer.editing_badge")).tone(UiTone::Accent));
            }

            if att_count > 0 {
                row_left = row_left.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .px(px(5.0))
                        .h(px(18.0))
                        .rounded(px(5.0))
                        .bg(theme.bg_panel)
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(
                            Icon::new(IconName::Image)
                                .size(px(10.5))
                                .color(theme.fg_muted),
                        )
                        .child(att_count.to_string()),
                );
            }

            if ref_count > 0 {
                row_left = row_left.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .flex_shrink_0()
                        .px(px(5.0))
                        .h(px(18.0))
                        .rounded(px(5.0))
                        .bg(theme.bg_panel)
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(
                            Icon::new(IconName::FileText)
                                .size(px(10.5))
                                .color(theme.fg_muted),
                        )
                        .child(ref_count.to_string()),
                );
            }

            let mut actions = div()
                .flex()
                .items_center()
                .gap(px(2.0))
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                    cx.stop_propagation();
                });

            if expandable {
                let expand_id = item.id.clone();

                let (expand_icon, tip) = if is_expanded {
                    (IconName::ChevronUp, collapse_tip.clone())
                } else {
                    (IconName::ChevronDown, expand_tip.clone())
                };

                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("queued-expand-{}", item.id)))
                        .debug_selector(move || format!("queued-expand:{idx}"))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .tooltip(tooltip_text(tip))
                        .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                            this.toggle_expanded(expand_id.clone(), cx);
                        }))
                        .child(Icon::new(expand_icon).size(px(12.0)).color(if is_expanded {
                            theme.accent
                        } else {
                            theme.fg_muted
                        })),
                );
            }

            if count > 1 {
                let can_move_up = idx > 0 && !is_editing;
                let up_id = item.id.clone();

                let mut up_btn = div()
                    .id(SharedString::from(format!("queued-up-{}", item.id)))
                    .debug_selector(move || format!("queued-up:{idx}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(px(5.0))
                    .tooltip(tooltip_text(move_up_tip.clone()))
                    .child(
                        Icon::new(IconName::ChevronUp)
                            .size(px(12.0))
                            .color(theme.fg_muted),
                    );

                if can_move_up {
                    up_btn = up_btn
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                            cx.emit(QueuedPromptsPanelEvent::Move {
                                item_id: up_id.clone(),
                                delta: -1,
                            });
                        }));
                } else {
                    up_btn = up_btn.opacity(0.3);
                }

                let can_move_down = idx + 1 < count && !is_editing;
                let down_id = item.id.clone();

                let mut down_btn = div()
                    .id(SharedString::from(format!("queued-down-{}", item.id)))
                    .debug_selector(move || format!("queued-down:{idx}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(20.0))
                    .rounded(px(5.0))
                    .tooltip(tooltip_text(move_down_tip.clone()))
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .size(px(12.0))
                            .color(theme.fg_muted),
                    );

                if can_move_down {
                    down_btn = down_btn
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                            cx.emit(QueuedPromptsPanelEvent::Move {
                                item_id: down_id.clone(),
                                delta: 1,
                            });
                        }));
                } else {
                    down_btn = down_btn.opacity(0.3);
                }

                actions = actions.child(up_btn).child(down_btn);
            }

            let edit_id = item.id.clone();

            let edit_icon_color = if is_editing {
                theme.accent
            } else {
                theme.fg_muted
            };

            let edit_btn = div()
                .id(SharedString::from(format!("queued-edit-{}", item.id)))
                .debug_selector(move || format!("queued-edit:{idx}"))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(tooltip_text(edit_tip.clone()))
                .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(QueuedPromptsPanelEvent::Edit(edit_id.clone()));
                }))
                .child(
                    Icon::new(IconName::Pencil)
                        .size(px(11.5))
                        .color(edit_icon_color),
                );

            let can_steer = !is_editing && !cancelling;
            let steer_id = item.id.clone();

            let row_steer_tip = if idx == 0 {
                first_steer_tip.clone()
            } else {
                steer_tip.clone()
            };

            let mut steer_btn = div()
                .id(SharedString::from(format!("queued-steer-{}", item.id)))
                .debug_selector(move || format!("queued-steer:{idx}"))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(px(5.0))
                .tooltip(tooltip_text(row_steer_tip))
                .child(
                    Icon::new(IconName::ArrowUp)
                        .size(px(12.0))
                        .color(if can_steer {
                            theme.accent
                        } else {
                            theme.fg_muted
                        }),
                );

            if can_steer {
                steer_btn = steer_btn
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                        cx.emit(QueuedPromptsPanelEvent::Steer(steer_id.clone()));
                    }));
            } else {
                steer_btn = steer_btn.opacity(0.3);
            }

            let remove_id = item.id.clone();

            let remove_btn = div()
                .id(SharedString::from(format!("queued-remove-{}", item.id)))
                .debug_selector(move || format!("queued-remove:{idx}"))
                .flex()
                .items_center()
                .justify_center()
                .size(px(20.0))
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip(tooltip_text(remove_tip.clone()))
                .on_click(cx.listener(move |_this, _event: &ClickEvent, _window, cx| {
                    cx.emit(QueuedPromptsPanelEvent::Remove(remove_id.clone()));
                }))
                .child(Icon::new(IconName::X).size(px(12.0)).color(theme.fg_muted));

            actions = actions.child(edit_btn).child(steer_btn).child(remove_btn);

            let row_bg = if is_editing {
                theme.accent_soft
            } else {
                theme.bg_control
            };

            let row_border = if is_editing {
                theme.accent
            } else {
                theme.border_subtle.opacity(0.6)
            };

            let top_line = div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .w_full()
                .child(row_left)
                .child(actions);

            let mut row = div()
                .id(SharedString::from(format!("queued-row-{}", item.id)))
                .debug_selector(move || format!("queued-row:{idx}"))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(row_border)
                .bg(row_bg)
                .child(top_line);

            if is_expanded {
                row = row.child(
                    div()
                        .debug_selector(move || format!("queued-expanded-body:{idx}"))
                        .w_full()
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border_subtle)
                        .bg(theme.bg_panel)
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_event, _window, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            ScrollArea::keyed(SharedString::from(format!(
                                "queued-expanded-{}",
                                item.id
                            )))
                            .max_h(px(140.0))
                            .px(px(8.0))
                            .py(px(6.0))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_size(px(12.0))
                                    .line_height(px(17.0))
                                    .text_color(theme.fg_primary)
                                    .child(item.text.clone()),
                            ),
                        ),
                );
            }

            if count > 1 {
                if !is_editing {
                    let drag_payload = DraggedQueuedPrompt {
                        item_id: item.id.clone(),
                        preview: preview_text,
                        index: idx,
                    };

                    row = row
                        .cursor_grab()
                        .on_drag(drag_payload, |dragged, _pos, _window, cx| {
                            cx.new(|_| DraggedQueuedPreview {
                                preview: dragged.preview.clone(),
                                index: dragged.index,
                            })
                        });
                }

                row = row
                    .can_drop(|value, _window, _cx| value.is::<DraggedQueuedPrompt>())
                    .drag_over::<DraggedQueuedPrompt>(move |style, dragged, _window, _cx| {
                        if dragged.index > idx {
                            style.border_t_2().border_color(drop_accent)
                        } else if dragged.index < idx {
                            style.border_b_2().border_color(drop_accent)
                        } else {
                            style
                        }
                    })
                    .on_drop(cx.listener(
                        move |this, dragged: &DraggedQueuedPrompt, _window, cx| {
                            this.handle_drop(&dragged.item_id, idx, cx);
                        },
                    ));
            }

            list = list.child(row);
        }

        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .w_full()
            .mb(px(8.0))
            .px(px(12.0))
            .py(px(9.0))
            .rounded(px(12.0))
            .border_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_panel)
            .child(header)
            .child(list);

        if count > VISIBLE_QUEUE_ROWS {
            let hidden = count.saturating_sub(VISIBLE_QUEUE_ROWS);

            let (toggle_icon, toggle_label) = if self.show_all {
                (IconName::ChevronUp, tr!(cx, "composer.queued_show_fewer"))
            } else {
                (
                    IconName::ChevronDown,
                    tr!(cx, "composer.queued_show_more", count = hidden),
                )
            };

            panel = panel.child(
                div()
                    .id("composer-queued-toggle-all")
                    .debug_selector(|| "queued-show-more".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(4.0))
                    .h(px(22.0))
                    .rounded(px(6.0))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                        this.show_all = !this.show_all;

                        cx.emit(QueuedPromptsPanelEvent::HeightChanged);
                        cx.notify();
                    }))
                    .child(Icon::new(toggle_icon).size(px(12.0)).color(theme.fg_muted))
                    .child(toggle_label),
            );
        }

        panel.into_any_element()
    }
}

pub fn is_queued_item_expandable(text: &str) -> bool {
    let mut chars = 0usize;

    for ch in text.chars() {
        if ch == '\n' {
            return true;
        }

        chars += 1;

        if chars > EXPANDABLE_QUEUE_TEXT_CHARS {
            return true;
        }
    }

    false
}

fn build_queued_single_line_preview(
    text: &str,
    att_count: usize,
    ref_count: usize,
) -> SharedString {
    let trimmed_start = text.trim_start();

    if trimmed_start.is_empty() {
        let fallback = if att_count > 0 && ref_count > 0 {
            format!("{att_count} images, {ref_count} files")
        } else if att_count > 0 {
            format!("{att_count} images")
        } else {
            format!("{ref_count} files")
        };

        return SharedString::from(fallback);
    }

    let mut out = String::with_capacity(trimmed_start.len().min(MAX_QUEUED_PREVIEW_CHARS * 2));

    for ch in trimmed_start.chars().take(MAX_QUEUED_PREVIEW_CHARS) {
        if ch == '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }

    SharedString::from(out)
}

fn alternate_submit_chord_label(os: OperatingSystem) -> &'static str {
    if os == OperatingSystem::Mac {
        "⇧⌘↩"
    } else {
        "Ctrl+Shift+Enter"
    }
}

#[cfg(test)]
mod tests {
    use super::{
        EXPANDABLE_QUEUE_TEXT_CHARS, MAX_QUEUED_PREVIEW_CHARS, build_queued_single_line_preview,
        is_queued_item_expandable,
    };

    #[test]
    fn queued_expandable_and_preview_stop_within_bounds() {
        assert!(!is_queued_item_expandable(
            &"a".repeat(EXPANDABLE_QUEUE_TEXT_CHARS)
        ));
        assert!(is_queued_item_expandable(
            &"a".repeat(EXPANDABLE_QUEUE_TEXT_CHARS + 1)
        ));
        assert!(is_queued_item_expandable("short\nline"));

        let long_multiline = format!("first\n{}", "x".repeat(MAX_QUEUED_PREVIEW_CHARS * 4));
        let preview = build_queued_single_line_preview(&long_multiline, 0, 0);

        assert!(!preview.contains('\n'));
        assert_eq!(preview.chars().count(), MAX_QUEUED_PREVIEW_CHARS);

        assert_eq!(
            build_queued_single_line_preview("   \n\t ", 2, 1).as_ref(),
            "2 images, 1 files"
        );
    }
}
