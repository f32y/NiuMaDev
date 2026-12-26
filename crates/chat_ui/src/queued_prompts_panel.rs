//! Independent GPUI sub-view for the queued prompts panel with drag-to-reorder, expand/collapse
//! previews, and pause/resume/steer/edit/remove actions.

use std::collections::HashSet;

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, EventEmitter, FontWeight, Hsla,
    InteractiveElement, IntoElement, MouseButton, OperatingSystem, ParentElement, Render,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{QueuePauseReason, QueuedPromptItem};
use nmd_ui::{
    ActiveTheme, Badge, Disableable, DragGrip, DragPreviewPill, Icon, IconButton, IconName,
    ScrollArea, StyledExt, Theme, UiSize, UiTone, h_between, h_stack, tooltip_text, v_stack,
};

pub const VISIBLE_QUEUE_ROWS: usize = 4;
const EXPANDABLE_QUEUE_TEXT_CHARS: usize = 96;
const MAX_QUEUED_PREVIEW_CHARS: usize = 240;

#[derive(Clone, Debug)]
struct PreparedQueuedPrompt {
    expandable: bool,
    preview: SharedString,
}

impl PreparedQueuedPrompt {
    fn from_item(item: &QueuedPromptItem) -> Self {
        Self {
            expandable: is_queued_item_expandable(&item.text),
            preview: build_queued_single_line_preview(
                &item.text,
                item.attachments.len(),
                item.references.as_ref().map_or(0, Vec::len),
            ),
        }
    }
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
        Self {
            items: Vec::new(),
            prepared_items: Vec::new(),
            paused_reason: None,
            editing_id: None,
            running: false,
            cancelling: false,
            show_all: false,
            expanded_ids: HashSet::new(),
            _subscriptions: vec![
                cx.observe_global::<Theme>(|_, cx| cx.notify()),
                cx.observe_global::<UiLocale>(|_, cx| cx.notify()),
            ],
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

        if !items_changed
            && self.paused_reason == paused_reason
            && self.editing_id == editing_id
            && self.running == running
            && self.cancelling == cancelling
        {
            return;
        }

        if items_changed {
            self.prepared_items = items.iter().map(PreparedQueuedPrompt::from_item).collect();
        }

        self.items = items;
        self.paused_reason = paused_reason;
        self.editing_id = editing_id;
        self.running = running;
        self.cancelling = cancelling;
        self.expanded_ids
            .retain(|id| self.items.iter().any(|item| &item.id == id));

        if self.items.len() <= VISIBLE_QUEUE_ROWS {
            self.show_all = false;
        }

        cx.notify();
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
        let Some(from) = self.items.iter().position(|e| e.id == dragged_id) else {
            return;
        };

        if from != target_idx && target_idx < self.items.len() {
            cx.emit(QueuedPromptsPanelEvent::Move {
                item_id: dragged_id.to_string(),
                delta: target_idx as isize - from as isize,
            });
        }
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
        let hover_bg = theme.bg_control_hover;

        let paused_badge = self.paused_reason.map(|reason| {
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

        let header_pills = [
            if self.paused_reason.is_some() {
                (
                    "composer-resume-queue",
                    "queued-resume",
                    tr!(cx, "composer.resume_queue"),
                    Some(IconName::Play),
                    Some(theme.accent_soft),
                    theme.accent,
                    QueuedPromptsPanelEvent::Resume,
                )
            } else {
                (
                    "composer-pause-queue",
                    "queued-pause",
                    tr!(cx, "composer.pause_queue"),
                    None,
                    None,
                    theme.fg_secondary,
                    QueuedPromptsPanelEvent::Pause,
                )
            },
            (
                "composer-clear-queue",
                "queued-clear",
                tr!(cx, "composer.clear_queue"),
                None,
                None,
                theme.fg_muted,
                QueuedPromptsPanelEvent::Clear,
            ),
        ];

        let mut header_actions = h_stack(4.0).flex_shrink_0();

        for (id, sel, label, icon, bg, fg, event) in header_pills {
            let mut pill = h_stack(4.0)
                .id(id)
                .debug_selector(move || sel.to_string())
                .h(px(22.0))
                .px(px(8.0))
                .rounded_full()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(event.clone())));

            if let Some(bg) = bg {
                pill = pill.bg(bg);
            }
            if let Some(icon) = icon {
                pill = pill.child(Icon::new(icon).size(px(11.0)).color(fg));
            }

            header_actions = header_actions.child(pill.child(label));
        }

        let header = h_between()
            .gap(px(8.0))
            .child(
                h_stack(6.0)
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

        let move_up_tip = tr!(cx, "composer.move_queued_up");
        let move_down_tip = tr!(cx, "composer.move_queued_down");
        let edit_tip = tr!(cx, "composer.edit_queued");
        let remove_tip = tr!(cx, "composer.remove_queued");
        let drag_tip = tr!(cx, "composer.drag_to_reorder");
        let expand_tip = tr!(cx, "composer.expand_queued");
        let collapse_tip = tr!(cx, "composer.collapse_queued");

        let steer_tip = if self.running {
            tr!(cx, "composer.steer_queued_interrupt")
        } else {
            tr!(cx, "composer.steer_queued")
        };

        let first_steer_tip = if self.running {
            tr!(
                cx,
                "composer.steer_queued_interrupt_shortcut",
                shortcut = alternate_submit_chord_label(cx.platform_info().os)
            )
        } else {
            steer_tip.clone()
        };

        let mut list = v_stack(4.0).w_full();

        for (idx, item) in self.items.iter().take(visible_count).enumerate() {
            let is_editing =
                self.editing_id.as_deref() == Some(item.id.as_str()) || item.editing == Some(true);

            let prepared = self
                .prepared_items
                .get(idx)
                .cloned()
                .unwrap_or_else(|| PreparedQueuedPrompt::from_item(item));
            let is_expanded = prepared.expandable && self.expanded_ids.contains(&item.id);
            let att_count = item.attachments.len();
            let ref_count = item.references.as_ref().map_or(0, Vec::len);

            let mut row_left = h_stack(6.0).min_w_0().flex_1();

            if count > 1 {
                let grip = h_stack(0.0)
                    .id(SharedString::from(format!("queued-grip-{}", item.id)))
                    .debug_selector(move || format!("queued-drag-handle:{idx}"))
                    .justify_center()
                    .flex_shrink_0()
                    .size(px(14.0))
                    .child(DragGrip::new(theme.fg_muted));

                row_left = row_left.child(if is_editing {
                    grip.opacity(0.3)
                } else {
                    grip.opacity(0.65).tooltip(tooltip_text(drag_tip.clone()))
                });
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
                        .ellipsis()
                        .text_size(px(12.5))
                        .text_color(theme.fg_primary)
                        .child(prepared.preview.clone()),
                );

            if is_editing {
                row_left = row_left
                    .child(Badge::new(tr!(cx, "composer.editing_badge")).tone(UiTone::Accent));
            }
            if att_count > 0 {
                row_left = row_left.child(render_count_pill(IconName::Image, att_count, theme));
            }
            if ref_count > 0 {
                row_left = row_left.child(render_count_pill(IconName::FileText, ref_count, theme));
            }

            let mut actions = h_stack(2.0)
                .flex_shrink_0()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

            if prepared.expandable {
                let expand_id = item.id.clone();

                let (icon, tip, color) = if is_expanded {
                    (IconName::ChevronUp, collapse_tip.clone(), theme.accent)
                } else {
                    (IconName::ChevronDown, expand_tip.clone(), theme.fg_muted)
                };

                actions = actions.child(queued_action_btn(
                    "expand",
                    &item.id,
                    idx,
                    icon,
                    false,
                    Some(color),
                    tip,
                    cx.listener(move |this, _, _, cx| this.toggle_expanded(expand_id.clone(), cx)),
                ));
            }

            let can_steer = !is_editing && !self.cancelling;

            let row_events = [
                (
                    "up",
                    IconName::ChevronUp,
                    !(idx > 0 && !is_editing),
                    None,
                    move_up_tip.clone(),
                    (count > 1).then(|| QueuedPromptsPanelEvent::Move {
                        item_id: item.id.clone(),
                        delta: -1,
                    }),
                ),
                (
                    "down",
                    IconName::ChevronDown,
                    !(idx + 1 < count && !is_editing),
                    None,
                    move_down_tip.clone(),
                    (count > 1).then(|| QueuedPromptsPanelEvent::Move {
                        item_id: item.id.clone(),
                        delta: 1,
                    }),
                ),
                (
                    "edit",
                    IconName::Pencil,
                    false,
                    Some(if is_editing {
                        theme.accent
                    } else {
                        theme.fg_muted
                    }),
                    edit_tip.clone(),
                    Some(QueuedPromptsPanelEvent::Edit(item.id.clone())),
                ),
                (
                    "steer",
                    IconName::ArrowUp,
                    !can_steer,
                    Some(if can_steer {
                        theme.accent
                    } else {
                        theme.fg_muted
                    }),
                    if idx == 0 {
                        first_steer_tip.clone()
                    } else {
                        steer_tip.clone()
                    },
                    Some(QueuedPromptsPanelEvent::Steer(item.id.clone())),
                ),
                (
                    "remove",
                    IconName::X,
                    false,
                    None,
                    remove_tip.clone(),
                    Some(QueuedPromptsPanelEvent::Remove(item.id.clone())),
                ),
            ];

            for (key, icon, disabled, color, tip, event) in row_events {
                if let Some(event) = event {
                    actions = actions.child(queued_action_btn(
                        key,
                        &item.id,
                        idx,
                        icon,
                        disabled,
                        color,
                        tip,
                        cx.listener(move |_, _, _, cx| cx.emit(event.clone())),
                    ));
                }
            }

            let (row_bg, row_border) = if is_editing {
                (theme.accent_soft, theme.accent)
            } else {
                (theme.bg_control, theme.border_subtle.opacity(0.6))
            };

            let mut row = v_stack(4.0)
                .id(SharedString::from(format!("queued-row-{}", item.id)))
                .debug_selector(move || format!("queued-row:{idx}"))
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(row_border)
                .bg(row_bg)
                .child(
                    h_between()
                        .gap(px(6.0))
                        .w_full()
                        .child(row_left)
                        .child(actions),
                );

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
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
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
                    let payload = DraggedQueuedPrompt {
                        item_id: item.id.clone(),
                        preview: prepared.preview,
                        index: idx,
                    };

                    row = row.cursor_grab().on_drag(payload, |d, _, _, cx| {
                        cx.new(|_| DraggedQueuedPreview {
                            preview: d.preview.clone(),
                            index: d.index,
                        })
                    });
                }

                let drop_accent = theme.accent;

                row = row
                    .can_drop(|v, _, _| v.is::<DraggedQueuedPrompt>())
                    .drag_over::<DraggedQueuedPrompt>(move |style, d, _, _| {
                        if d.index > idx {
                            style.border_t_2().border_color(drop_accent)
                        } else if d.index < idx {
                            style.border_b_2().border_color(drop_accent)
                        } else {
                            style
                        }
                    })
                    .on_drop(cx.listener(move |this, d: &DraggedQueuedPrompt, _, cx| {
                        this.handle_drop(&d.item_id, idx, cx);
                    }));
            }

            list = list.child(row);
        }

        let mut panel = v_stack(6.0)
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
            let (icon, label) = if self.show_all {
                (IconName::ChevronUp, tr!(cx, "composer.queued_show_fewer"))
            } else {
                (
                    IconName::ChevronDown,
                    tr!(
                        cx,
                        "composer.queued_show_more",
                        count = count.saturating_sub(VISIBLE_QUEUE_ROWS)
                    ),
                )
            };

            panel = panel.child(
                h_stack(4.0)
                    .id("composer-queued-toggle-all")
                    .debug_selector(|| "queued-show-more".to_string())
                    .justify_center()
                    .h(px(22.0))
                    .rounded(px(6.0))
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.fg_secondary)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_all = !this.show_all;
                        cx.emit(QueuedPromptsPanelEvent::HeightChanged);
                        cx.notify();
                    }))
                    .child(Icon::new(icon).size(px(12.0)).color(theme.fg_muted))
                    .child(label),
            );
        }

        panel.into_any_element()
    }
}

pub fn is_queued_item_expandable(text: &str) -> bool {
    text.chars()
        .take(EXPANDABLE_QUEUE_TEXT_CHARS + 1)
        .enumerate()
        .any(|(idx, ch)| ch == '\n' || idx >= EXPANDABLE_QUEUE_TEXT_CHARS)
}

fn build_queued_single_line_preview(
    text: &str,
    att_count: usize,
    ref_count: usize,
) -> SharedString {
    let trimmed = text.trim_start();

    if trimmed.is_empty() {
        return SharedString::from(match (att_count > 0, ref_count > 0) {
            (true, true) => format!("{att_count} images, {ref_count} files"),
            (true, false) => format!("{att_count} images"),
            _ => format!("{ref_count} files"),
        });
    }

    SharedString::from(
        trimmed
            .chars()
            .take(MAX_QUEUED_PREVIEW_CHARS)
            .map(|ch| if ch == '\n' { ' ' } else { ch })
            .collect::<String>(),
    )
}

#[allow(clippy::too_many_arguments)]
fn queued_action_btn(
    key: &str,
    item_id: &str,
    idx: usize,
    icon: IconName,
    disabled: bool,
    color: Option<Hsla>,
    tip: SharedString,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let sel = format!("queued-{key}:{idx}");

    let mut btn = IconButton::new(SharedString::from(format!("queued-{key}-{item_id}")), icon)
        .debug_selector(move || sel.clone())
        .size(UiSize::Xxs)
        .ghost()
        .disabled(disabled)
        .tooltip(tooltip_text(tip))
        .on_click(on_click);

    if let Some(color) = color {
        btn = btn.icon_color(color);
    }

    btn.into_any_element()
}

fn render_count_pill(icon: IconName, count: usize, theme: &Theme) -> impl IntoElement {
    h_stack(3.0)
        .flex_shrink_0()
        .px(px(5.0))
        .h(px(18.0))
        .rounded(px(5.0))
        .bg(theme.bg_panel)
        .text_size(px(11.0))
        .text_color(theme.fg_muted)
        .child(Icon::new(icon).size(px(10.5)).color(theme.fg_muted))
        .child(count.to_string())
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

        let preview = build_queued_single_line_preview(
            &format!("first\n{}", "x".repeat(MAX_QUEUED_PREVIEW_CHARS * 4)),
            0,
            0,
        );
        assert!(!preview.contains('\n'));
        assert_eq!(preview.chars().count(), MAX_QUEUED_PREVIEW_CHARS);
        assert_eq!(
            build_queued_single_line_preview("   \n\t ", 2, 1).as_ref(),
            "2 images, 1 files"
        );
    }
}
