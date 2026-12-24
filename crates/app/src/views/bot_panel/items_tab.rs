//! Items sub-tab inside `BotPanelView`: pinned `NeedsYou` interactive question cards,
//! status filters, inline item creation, quick status toggles, and expandable timelines.

use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, Context, Div, FontWeight, InteractiveElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use nmd_base::FieldPatch;
use nmd_base::id::BotItemId;
use nmd_bot::{BotItemRef, CreateBotItemRequest, UpdateBotItemRequest};
use nmd_i18n::tr;
use nmd_protocol::bot::{BotActorType, BotItemEventType, BotItemRecord, BotItemStatus};
use nmd_ui::{
    ActiveTheme, Badge, Button, Disableable, EmptyState, Icon, IconButton, IconName, ToastTone,
    UiSize, UiTone, tooltip_text,
};
use serde_json::Value;

use super::BotPanelView;
use crate::app_runtime::now_ms;
use crate::app_state::format_relative_time;

const ITEM_FILTERS: [Option<BotItemStatus>; 7] = [
    None,
    Some(BotItemStatus::NeedsYou),
    Some(BotItemStatus::Working),
    Some(BotItemStatus::Waiting),
    Some(BotItemStatus::Planned),
    Some(BotItemStatus::Done),
    Some(BotItemStatus::Canceled),
];

impl BotPanelView {
    pub(super) fn render_items_tab(&mut self, cx: &mut Context<Self>) -> Div {
        let (bg_panel, bg_control, accent, accent_soft, fg_primary, fg_secondary) = {
            let theme = cx.theme();

            (
                theme.bg_panel,
                theme.bg_control,
                theme.accent,
                theme.accent_soft,
                theme.fg_primary,
                theme.fg_secondary,
            )
        };

        let mut container = div().flex().flex_col().gap(px(12.0)).w_full();

        if !self.cached_needs_you.is_empty() {
            let needs_you_items = Rc::clone(&self.cached_needs_you);

            let mut pinned = div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(bg_panel)
                .border_1()
                .border_color(accent.opacity(0.45))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .size(px(14.0))
                                .color(accent),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(fg_primary)
                                .child(tr!(cx, "bot.item_needs_you_header")),
                        ),
                );

            for item in needs_you_items.iter() {
                pinned = pinned.child(self.render_needs_you_card(item, cx));
            }

            container = container.child(pinned);
        }

        // Filter chips + New Item toggle row.
        let mut filter_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .flex_wrap();

        let mut chips = div().flex().items_center().gap(px(4.0)).flex_wrap();

        for filter in ITEM_FILTERS {
            let is_selected = self.item_filter == filter;
            let label = item_filter_label(filter, cx);

            let bg = if is_selected { accent_soft } else { bg_control };

            let fg = if is_selected { accent } else { fg_secondary };

            let dom_key = filter.map_or("all", BotItemStatus::as_str);

            chips = chips.child(
                div()
                    .id(SharedString::from(format!("bot-item-filter-{dom_key}")))
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded_full()
                    .bg(bg)
                    .text_size(px(11.0))
                    .font_weight(if is_selected {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(fg)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        if this.item_filter != filter {
                            this.item_filter = filter;

                            cx.notify();
                        }
                    }))
                    .child(label),
            );
        }

        filter_bar = filter_bar.child(chips).child(
            Button::new("bot-item-toggle-new", tr!(cx, "bot.item_new"))
                .size(UiSize::Xs)
                .secondary()
                .icon(if self.show_new_item_form {
                    IconName::X
                } else {
                    IconName::Plus
                })
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.show_new_item_form = !this.show_new_item_form;

                    cx.notify();
                })),
        );

        container = container.child(filter_bar);

        if self.show_new_item_form {
            container = container.child(self.render_new_item_form(cx));
        }

        let items = Rc::clone(&self.cached_filtered_items);

        if items.is_empty() {
            container = container.child(div().py(px(24.0)).child(EmptyState::new(
                IconName::Kanban,
                tr!(cx, "bot.items_empty"),
            )));
        } else {
            let mut list = div().flex().flex_col().gap(px(8.0)).w_full();

            for item in items.iter() {
                list = list.child(self.render_item_card(item, cx));
            }

            container = container.child(list);
        }

        container
    }

    fn render_needs_you_card(&self, item: &BotItemRecord, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let item_id = item.id.clone();
        let version = item.version;

        let ask_text = item
            .question
            .as_ref()
            .map(|q| q.ask.clone())
            .unwrap_or_else(|| item.title.clone());

        let options = item
            .question
            .as_ref()
            .map(|q| q.options.clone())
            .unwrap_or_default();

        let is_active_input = self
            .answering_item_id
            .as_ref()
            .map(|id| id == &item.id)
            .unwrap_or_else(|| {
                self.cached_needs_you
                    .first()
                    .is_some_and(|first| first.id == item.id)
            });

        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .rounded(px(7.0))
            .bg(theme.bg_canvas)
            .border_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(SharedString::from(format!(
                                "#{} {}",
                                item.number, item.title
                            ))),
                    )
                    .when_some(item.origin_chat_id.clone(), |el, chat_id| {
                        let store_open = self.store.clone();

                        el.child(
                            Button::new(
                                SharedString::from(format!(
                                    "bot-item-open-chat-{}",
                                    item.id.as_str()
                                )),
                                tr!(cx, "bot.item_open_chat"),
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .on_click(move |_ev, _window, cx| {
                                store_open.update(cx, |store, cx| {
                                    store.select_chat(&chat_id, cx);
                                });
                            }),
                        )
                    }),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.fg_secondary)
                    .child(SharedString::from(ask_text)),
            );

        if !options.is_empty() {
            let mut option_row = div().flex().items_center().gap(px(6.0)).flex_wrap();

            for (idx, option_text) in options.iter().enumerate() {
                let target_id = item_id.clone();
                let answer = option_text.clone();

                option_row = option_row.child(
                    Button::new(
                        SharedString::from(format!("bot-item-opt-{}-{idx}", item.id.as_str())),
                        SharedString::from(option_text.clone()),
                    )
                    .size(UiSize::Xs)
                    .secondary()
                    .disabled(self.item_busy)
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        this.submit_item_answer(
                            target_id.clone(),
                            answer.clone(),
                            Some(version),
                            window,
                            cx,
                        );
                    })),
                );
            }

            card = card.child(option_row);
        }

        if is_active_input {
            let target_id = item_id.clone();

            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().flex_1().min_w_0().child(self.answer_input.clone()))
                    .child(
                        Button::new(
                            SharedString::from(format!("bot-item-send-{}", item.id.as_str())),
                            tr!(cx, "bot.item_send_answer"),
                        )
                        .size(UiSize::Sm)
                        .primary()
                        .disabled(self.item_busy)
                        .on_click(cx.listener(
                            move |this, _ev, window, cx| {
                                let text = this.answer_input.read(cx).text().trim().to_string();

                                if !text.is_empty() {
                                    this.submit_item_answer(
                                        target_id.clone(),
                                        text,
                                        Some(version),
                                        window,
                                        cx,
                                    );
                                }
                            },
                        )),
                    ),
            );
        } else {
            let select_id = item_id;

            card = card.child(
                Button::new(
                    SharedString::from(format!("bot-item-reply-focus-{}", item.id.as_str())),
                    tr!(cx, "bot.item_send_answer"),
                )
                .size(UiSize::Xs)
                .ghost()
                .on_click(cx.listener(move |this, _ev, window, cx| {
                    this.answering_item_id = Some(select_id.clone());

                    this.answer_input
                        .update(cx, |input, cx| input.clear(window, cx));

                    cx.notify();
                })),
            );
        }

        card
    }

    fn render_new_item_form(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .bg(theme.bg_panel)
            .border_1()
            .border_color(theme.border_subtle)
            .child(self.new_item_title.clone())
            .child(self.new_item_desc.clone())
            .child(
                div().flex().justify_end().gap(px(6.0)).child(
                    Button::new("bot-item-create-submit", tr!(cx, "bot.item_create_btn"))
                        .size(UiSize::Sm)
                        .primary()
                        .disabled(self.item_busy)
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.submit_create_item(window, cx);
                        })),
                ),
            )
    }

    fn render_item_card(&self, item: &BotItemRecord, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let expand_key = item_expand_key(&item.id);
        let is_expanded = self.expanded_keys.contains(&expand_key);
        let item_id_expand = item.id.clone();
        let item_id_toggle = item.id.clone();

        let next_status = if item.status.is_open() {
            BotItemStatus::Done
        } else {
            BotItemStatus::Working
        };

        let version = item.version;
        let current_ms = now_ms();

        let mut card =
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme.bg_panel)
                .border_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "bot-item-header-{}",
                                    item.id.as_str()
                                )))
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .flex_1()
                                .min_w_0()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    this.toggle_item_expanded(item_id_expand.clone(), cx);
                                }))
                                .child(
                                    Badge::new(item_status_label(item.status, cx))
                                        .tone(item_status_tone(item.status)),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .text_color(theme.fg_muted)
                                        .child(SharedString::from(format!("#{}", item.number))),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.fg_primary)
                                        .truncate()
                                        .child(SharedString::from(item.title.clone())),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .flex_shrink_0()
                                .child(div().text_size(px(10.5)).text_color(theme.fg_muted).child(
                                    format_relative_time(item.last_activity_at_ms, current_ms),
                                ))
                                .child(
                                    IconButton::new(
                                        SharedString::from(format!(
                                            "bot-item-status-toggle-{}",
                                            item.id.as_str()
                                        )),
                                        if item.status.is_open() {
                                            IconName::CircleCheck
                                        } else {
                                            IconName::RotateCcw
                                        },
                                    )
                                    .size(UiSize::Xs)
                                    .ghost()
                                    .tooltip(tooltip_text(if item.status.is_open() {
                                        tr!(cx, "bot.item_mark_done")
                                    } else {
                                        tr!(cx, "bot.item_reopen")
                                    }))
                                    .on_click(cx.listener(
                                        move |this, _ev, _window, cx| {
                                            this.update_item_status(
                                                item_id_toggle.clone(),
                                                next_status,
                                                version,
                                                cx,
                                            );
                                        },
                                    )),
                                ),
                        ),
                );

        if !item.description.trim().is_empty() {
            card = card.child(
                div()
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .text_color(theme.fg_secondary)
                    .child(SharedString::from(item.description.clone())),
            );
        }

        if let Some(note) = item
            .wait_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            card = card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(SharedString::from(note.to_string())),
            );
        }

        if is_expanded {
            let mut timeline = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .mt(px(4.0))
                .pt(px(6.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "bot.item_timeline")),
                );

            if let Some(detail) = self.item_details.get(&item.id) {
                for ev in detail.events.iter().rev().take(8) {
                    let summary = format_item_event_summary(ev.event_type, &ev.payload);

                    timeline = timeline.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .text_size(px(11.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(theme.fg_secondary)
                                    .truncate()
                                    .child(SharedString::from(summary)),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(theme.fg_muted)
                                    .child(format_relative_time(ev.created_at_ms, current_ms)),
                            ),
                    );
                }
            } else if self.loading_item_details.contains(&item.id) {
                timeline = timeline.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child("..."),
                );
            }

            card = card.child(timeline);
        }

        card
    }

    fn toggle_item_expanded(&mut self, item_id: BotItemId, cx: &mut Context<Self>) {
        let key = item_expand_key(&item_id);

        if self.expanded_keys.remove(&key) {
            cx.notify();

            return;
        }

        self.expanded_keys.insert(key);

        if !self.loading_item_details.contains(&item_id) {
            self.loading_item_details.insert(item_id.clone());

            let runtime = self.store.read(cx).runtime().clone();
            let target_id = item_id.clone();

            let fut = runtime.get_bot_item_detail(BotItemRef::Id(item_id), cx);

            cx.spawn(async move |this, cx| {
                let res = fut.await;

                let _ = this.update(cx, |this, cx| {
                    this.loading_item_details.remove(&target_id);

                    if let Ok(detail) = res {
                        this.item_details.insert(target_id, detail);
                    }

                    cx.notify();
                });
            })
            .detach();
        }

        cx.notify();
    }

    fn submit_create_item(&mut self, window: &Window, cx: &mut Context<Self>) {
        let title = self.new_item_title.read(cx).text().trim().to_string();

        if title.is_empty() || self.item_busy {
            return;
        }

        let description = self.new_item_desc.read(cx).text().trim().to_string();
        let runtime = self.store.read(cx).runtime().clone();

        let request = CreateBotItemRequest {
            bot_id: self.bot_id.clone(),
            origin_chat_id: None,
            title,
            description,
            done_means: String::new(),
            status: BotItemStatus::Planned,
            wait_note: None,
            question: None,
            links: Vec::new(),
            actor_type: BotActorType::Owner,
        };

        self.item_busy = true;

        self.new_item_title
            .update(cx, |input, cx| input.clear(window, cx));

        self.new_item_desc
            .update(cx, |input, cx| input.clear(window, cx));

        self.show_new_item_form = false;

        cx.notify();

        let fut = runtime.create_bot_item(request, cx);
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            let _ = this.update(cx, |this, cx| {
                this.item_busy = false;

                cx.notify();
            });

            match res {
                Ok(_) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "bot.item_created_toast"),
                            None,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "bot.save_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }

    fn submit_item_answer(
        &mut self,
        item_id: BotItemId,
        answer_text: String,
        expected_version: Option<u64>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.item_busy {
            return;
        }

        let runtime = self.store.read(cx).runtime().clone();

        self.item_busy = true;

        self.answer_input
            .update(cx, |input, cx| input.clear(window, cx));

        cx.notify();

        let fut = runtime.answer_bot_item(
            BotItemRef::Id(item_id.clone()),
            answer_text,
            expected_version,
            cx,
        );

        let overlays = self.overlays.downgrade();

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            let _ = this.update(cx, |this, cx| {
                this.item_busy = false;

                this.item_details.remove(&item_id);

                cx.notify();
            });

            match res {
                Ok(_) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "bot.item_answered_toast"),
                            None,
                            cx,
                        );
                    });
                }
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "bot.save_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }

    fn update_item_status(
        &mut self,
        item_id: BotItemId,
        status: BotItemStatus,
        expected_version: u64,
        cx: &mut Context<Self>,
    ) {
        let runtime = self.store.read(cx).runtime().clone();

        let request = UpdateBotItemRequest {
            item_ref: BotItemRef::Id(item_id.clone()),
            expected_version: Some(expected_version),
            title: None,
            description: None,
            done_means: None,
            status: Some(status),
            wait_note: FieldPatch::Unchanged,
            question: FieldPatch::Unchanged,
            append_links: Vec::new(),
            comment: None,
            actor_type: BotActorType::Owner,
        };

        let fut = runtime.update_bot_item(request, cx);
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |this, cx| {
            let res = fut.await;

            let _ = this.update(cx, |this, cx| {
                this.item_details.remove(&item_id);

                cx.notify();
            });

            if let Err(err) = res {
                let _ = overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "bot.save_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        })
        .detach();
    }
}

fn item_expand_key(item_id: &BotItemId) -> SharedString {
    SharedString::from(format!("item:{}", item_id.as_str()))
}

fn item_filter_label(filter: Option<BotItemStatus>, cx: &App) -> SharedString {
    match filter {
        None => tr!(cx, "bot.item_filter_all"),
        Some(status) => item_status_label(status, cx),
    }
}

fn item_status_label(status: BotItemStatus, cx: &App) -> SharedString {
    match status {
        BotItemStatus::Planned => tr!(cx, "bot.item_status_planned"),
        BotItemStatus::Working => tr!(cx, "bot.item_status_working"),
        BotItemStatus::Waiting => tr!(cx, "bot.item_status_waiting"),
        BotItemStatus::NeedsYou => tr!(cx, "bot.item_status_needs_you"),
        BotItemStatus::Done => tr!(cx, "bot.item_status_done"),
        BotItemStatus::Canceled => tr!(cx, "bot.item_status_canceled"),
    }
}

fn item_status_tone(status: BotItemStatus) -> UiTone {
    match status {
        BotItemStatus::Planned => UiTone::Neutral,
        BotItemStatus::Working => UiTone::Accent,
        BotItemStatus::Waiting => UiTone::Neutral,
        BotItemStatus::NeedsYou => UiTone::Warn,
        BotItemStatus::Done => UiTone::Ok,
        BotItemStatus::Canceled => UiTone::Danger,
    }
}

fn format_item_event_summary(event_type: BotItemEventType, payload: &Value) -> String {
    match event_type {
        BotItemEventType::Created => "Created".to_string(),
        BotItemEventType::StatusChanged => {
            let to = payload
                .get("to")
                .and_then(|v| v.as_str())
                .unwrap_or("updated");

            format!("Status -> {to}")
        }
        BotItemEventType::Asked => payload
            .get("ask")
            .and_then(|v| v.as_str())
            .map(|ask| format!("Asked: {ask}"))
            .unwrap_or_else(|| "Asked owner".to_string()),
        BotItemEventType::Answered => payload
            .get("answer")
            .and_then(|v| v.as_str())
            .map(|ans| format!("Answered: {ans}"))
            .unwrap_or_else(|| "Owner answered".to_string()),
        BotItemEventType::Comment => payload
            .get("comment")
            .and_then(|v| v.as_str())
            .unwrap_or("Comment")
            .to_string(),
        BotItemEventType::Linked => "Attached link".to_string(),
        BotItemEventType::Updated => "Updated".to_string(),
    }
}
