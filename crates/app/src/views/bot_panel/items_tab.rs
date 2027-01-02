//! Items sub-tab view for `BotPanelView`: pinned `NeedsYou` interactive question cards,
//! status filters, inline item creation, quick status toggles, and expandable timelines.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    App, AppContext, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px,
};
use nmd_base::FieldUpdate;
use nmd_base::id::{BotId, BotItemId, DeviceId};
use nmd_bot::{BotItemDetail, BotItemRef, CreateBotItemRequest, UpdateBotItemRequest};
use nmd_i18n::tr;
use nmd_protocol::bot::{BotActorType, BotItemEventType, BotItemRecord, BotItemStatus};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, Badge, Button, CollapsibleReveal, Disableable,
    FilterChipBar, FilterChipItem, Icon, IconButton, IconName, Spinner, StyledExt, TextInputView,
    UiSize, UiTone, h_between_gap, h_stack, h_wrap, render_rotating_chevron, text_el, tooltip_text,
    v_stack,
};
use serde_json::Value;

use crate::app_runtime::{call_tokio, now_ms};
use crate::app_state::{AppState, BotItemsStore, format_relative_time};
use crate::views::ShellOverlayState;
use crate::views::bot_panel::{
    bot_card, bot_card_section, bot_empty_state, bot_new_toggle_button, bot_open_chat_button,
    bump_remote_bot_detail_if_ok, observe_active_bot_store, remote_item_to_record,
    resolve_bot_chat_display_name, spawn_bot_mutation,
};
use crate::views::view_helpers::observe_active_theme_locale;

const ITEM_FILTERS: [Option<BotItemStatus>; 7] = [
    None,
    Some(BotItemStatus::NeedsYou),
    Some(BotItemStatus::Working),
    Some(BotItemStatus::Waiting),
    Some(BotItemStatus::Planned),
    Some(BotItemStatus::Done),
    Some(BotItemStatus::Canceled),
];

pub(super) struct BotItemsTab {
    host_id: Option<DeviceId>,
    bot_id: BotId,
    store: Entity<AppState>,
    bot_items_store: Entity<BotItemsStore>,
    overlays: Entity<ShellOverlayState>,
    active: bool,
    last_items_revision: u64,
    remote_items: Vec<BotItemRecord>,
    remote_version: u64,
    item_filter: Option<BotItemStatus>,
    cached_items_key: (u64, Option<BotItemStatus>),
    cached_needs_you: Rc<[BotItemRecord]>,
    cached_filtered_items: Rc<[BotItemRecord]>,
    show_new_item_form: bool,
    new_item_title: Entity<TextInputView>,
    new_item_desc: Entity<TextInputView>,
    answering_item_id: Option<BotItemId>,
    answer_input: Entity<TextInputView>,
    disclosures: AnimatedDisclosureSet,
    item_details: HashMap<BotItemId, BotItemDetail>,
    loading_item_details: HashSet<BotItemId>,
    busy: bool,
    _subscriptions: Vec<Subscription>,
}

impl BotItemsTab {
    pub(super) fn new(
        host_id: Option<DeviceId>,
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        active: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let bot_items_store = store.read(cx).bot_items_store().clone();
        let last_items_revision = bot_items_store.read(cx).revision();

        let new_item_title =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.item_title_placeholder")));
        let new_item_desc =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.item_desc_placeholder")));
        let answer_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.item_answer_placeholder")));

        let subscriptions = if host_id.is_some() {
            let [theme_sub, locale_sub] =
                observe_active_theme_locale(cx, |this: &Self| this.active);
            vec![theme_sub, locale_sub]
        } else {
            observe_active_bot_store(
                &bot_items_store,
                |this: &Self| this.active,
                Self::sync_from_store,
                cx,
            )
        };

        let mut tab = Self {
            host_id,
            bot_id,
            store,
            bot_items_store,
            overlays,
            active,
            last_items_revision,
            remote_items: Vec::new(),
            remote_version: 0,
            item_filter: None,
            cached_items_key: (u64::MAX, None),
            cached_needs_you: Rc::from([]),
            cached_filtered_items: Rc::from([]),
            show_new_item_form: false,
            new_item_title,
            new_item_desc,
            answering_item_id: None,
            answer_input,
            disclosures: AnimatedDisclosureSet::new(),
            item_details: HashMap::new(),
            loading_item_details: HashSet::new(),
            busy: false,
            _subscriptions: subscriptions,
        };
        tab.ensure_cache(cx);

        tab
    }

    pub(super) fn set_remote_items(&mut self, items: Vec<BotItemRecord>, cx: &mut Context<Self>) {
        if self.remote_items == items {
            return;
        }

        self.remote_items = items;
        self.remote_version = self.remote_version.wrapping_add(1);
        self.ensure_cache(cx);

        if self.active {
            cx.notify();
        }
    }

    pub(super) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }

        self.active = active;

        if active {
            self.sync_from_store(cx);
            cx.notify();
        }
    }

    fn sync_from_store(&mut self, cx: &Context<Self>) -> bool {
        if self.host_id.is_some() {
            return self.ensure_cache(cx);
        }

        let rev = self.bot_items_store.read(cx).revision();

        if rev == self.last_items_revision {
            return false;
        }

        self.last_items_revision = rev;

        self.ensure_cache(cx)
    }

    fn ensure_cache(&mut self, cx: &Context<Self>) -> bool {
        let rev = if self.host_id.is_some() {
            self.remote_version
        } else {
            self.last_items_revision
        };

        let key = (rev, self.item_filter);

        if self.cached_items_key == key {
            return false;
        }

        self.cached_items_key = key;
        let mut needs_you = Vec::new();
        let mut filtered = Vec::new();

        if self.host_id.is_some() {
            for item in &self.remote_items {
                if item.status == BotItemStatus::NeedsYou {
                    needs_you.push(item.clone());
                }
                if self.item_filter.is_none_or(|status| item.status == status) {
                    filtered.push(item.clone());
                }
            }
        } else {
            let snapshot = self.bot_items_store.read(cx).snapshot();

            for item in &snapshot.items {
                if item.bot_id != self.bot_id {
                    continue;
                }
                if item.status == BotItemStatus::NeedsYou {
                    needs_you.push(item.clone());
                }
                if self.item_filter.is_none_or(|status| item.status == status) {
                    filtered.push(item.clone());
                }
            }
        }

        let changed = self.cached_needs_you.as_ref() != needs_you.as_slice()
            || self.cached_filtered_items.as_ref() != filtered.as_slice();

        if changed {
            self.cached_needs_you = Rc::from(needs_you);
            self.cached_filtered_items = Rc::from(filtered);
        }

        if self
            .answering_item_id
            .as_ref()
            .is_some_and(|id| !self.cached_needs_you.iter().any(|item| &item.id == id))
        {
            self.answering_item_id = None;
        }

        changed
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

        let mut card = v_stack(8.0)
            .p(px(10.0))
            .surface(7.0, theme.border_subtle, theme.bg_canvas)
            .child(
                h_between_gap(6.0)
                    .child(
                        text_el(
                            12.0,
                            theme.fg_primary,
                            SharedString::from(format!("#{} {}", item.number, item.title)),
                        )
                        .font_weight(FontWeight::SEMIBOLD),
                    )
                    .when_some(item.origin_chat_id.clone(), |el, chat_id| {
                        let chat_name = resolve_bot_chat_display_name(
                            self.host_id.as_ref(),
                            &chat_id,
                            &self.bot_id,
                            Some(&item.title),
                            self.store.read(cx),
                            cx,
                        );

                        el.child(bot_open_chat_button(
                            SharedString::from(format!("bot-item-open-chat-{}", item.id.as_str())),
                            chat_name,
                            self.host_id.clone(),
                            chat_id,
                            self.bot_id.clone(),
                            self.store.clone(),
                            self.overlays.clone(),
                            cx,
                        ))
                    }),
            )
            .child(
                text_el(12.0, theme.fg_secondary, SharedString::from(ask_text))
                    .line_height(px(17.0)),
            );

        if !options.is_empty() {
            let mut option_row = h_wrap(6.0);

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
                    .disabled(self.busy)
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
                h_stack(6.0)
                    .child(div().flex_min_w_0().child(self.answer_input.clone()))
                    .child(
                        Button::new(
                            SharedString::from(format!("bot-item-send-{}", item.id.as_str())),
                            tr!(cx, "bot.item_send_answer"),
                        )
                        .size(UiSize::Sm)
                        .primary()
                        .disabled(self.busy)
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
        bot_card(8.0, cx)
            .child(self.new_item_title.clone())
            .child(self.new_item_desc.clone())
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(6.0))
                    .child(
                        Button::new("bot-item-create-cancel", tr!(cx, "common.cancel"))
                            .size(UiSize::Sm)
                            .ghost()
                            .on_click(cx.listener(|this, _ev, _window, cx| {
                                if this.show_new_item_form {
                                    this.show_new_item_form = false;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        Button::new("bot-item-create-submit", tr!(cx, "bot.item_create_btn"))
                            .size(UiSize::Sm)
                            .primary()
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.submit_create_item(window, cx);
                            })),
                    ),
            )
    }

    fn render_item_card(&self, item: &BotItemRecord, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let expand_key = item_expand_key(&item.id);
        let is_open = self.disclosures.is_open(&expand_key);
        let is_mounted = self.disclosures.is_mounted(&expand_key);
        let initial_open = self.disclosures.initial_open(&expand_key);
        let item_id_expand = item.id.clone();
        let item_id_toggle = item.id.clone();
        let header_id = SharedString::from(format!("bot-item-header-{}", item.id.as_str()));
        let header_debug_id = header_id.clone();

        let next_status = if item.status.is_open() {
            BotItemStatus::Done
        } else {
            BotItemStatus::Working
        };

        let version = item.version;
        let current_ms = now_ms();

        let mut card = bot_card(6.0, cx).child(
            h_between_gap(6.0)
                .child(
                    h_stack(6.0)
                        .id(header_id)
                        .debug_selector(move || header_debug_id.to_string())
                        .flex_min_w_0()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.toggle_item_expanded(item_id_expand.clone(), cx);
                        }))
                        .child(render_rotating_chevron(
                            SharedString::from(format!("bot-item-chevron-{}", item.id.as_str())),
                            is_open,
                            px(12.0),
                            theme.fg_muted,
                        ))
                        .child(
                            Badge::new(item_status_label(item.status, cx))
                                .tone(item_status_tone(item.status)),
                        )
                        .child(text_el(
                            11.5,
                            theme.fg_muted,
                            SharedString::from(format!("#{}", item.number)),
                        ))
                        .child(
                            text_el(
                                12.5,
                                theme.fg_primary,
                                SharedString::from(item.title.clone()),
                            )
                            .ellipsis()
                            .font_weight(FontWeight::MEDIUM),
                        ),
                )
                .child(
                    h_stack(4.0)
                        .flex_shrink_0()
                        .child(text_el(
                            10.5,
                            theme.fg_muted,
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
                text_el(
                    11.5,
                    theme.fg_secondary,
                    SharedString::from(item.description.clone()),
                )
                .line_height(px(16.0)),
            );
        }

        if let Some(note) = item
            .wait_note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            card = card.child(text_el(
                11.0,
                theme.fg_muted,
                SharedString::from(note.to_string()),
            ));
        }

        if is_mounted {
            let mut timeline = bot_card_section(tr!(cx, "bot.item_timeline"), cx);

            if let Some(detail) = self.item_details.get(&item.id) {
                for ev in detail.events.iter().rev().take(8) {
                    let summary = format_item_event_summary(ev.event_type, &ev.payload, cx);

                    timeline = timeline.child(
                        h_between_gap(6.0)
                            .text_size(px(11.0))
                            .child(
                                div()
                                    .flex_min_w_0()
                                    .text_color(theme.fg_secondary)
                                    .truncate()
                                    .child(summary),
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
                    h_stack(6.0)
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(Spinner::new().size(px(11.0)).color(theme.fg_muted))
                        .child(tr!(cx, "bot.item_timeline_loading")),
                );
            }

            card = card.child(
                CollapsibleReveal::new(
                    SharedString::from(format!("bot-item-reveal-{}", item.id.as_str())),
                    is_open,
                    timeline,
                )
                .initial_open(initial_open),
            );
        }

        card
    }

    fn toggle_item_expanded(&mut self, item_id: BotItemId, cx: &mut Context<Self>) {
        let key = item_expand_key(&item_id);

        let now_open = self.disclosures.toggle(
            key,
            |this: &mut Self| &mut this.disclosures,
            |_this, _key, cx| cx.notify(),
            cx,
        );

        if !now_open {
            cx.notify();
            return;
        }

        if !self.loading_item_details.contains(&item_id) {
            self.loading_item_details.insert(item_id.clone());
            let target_id = item_id.clone();

            if let Some(host_id) = self.host_id.clone() {
                if let Some(manager) = self.store.read(cx).runtime().remote_peers() {
                    let fut = call_tokio(cx, "remote get bot item detail failed", async move {
                        manager
                            .get_bot_item_detail(host_id, item_id)
                            .await
                            .map(|payload| BotItemDetail {
                                item: remote_item_to_record(&payload.item),
                                events: payload.events,
                            })
                            .map_err(anyhow::Error::from)
                    });
                    self.spawn_item_detail_fetch(target_id, fut, cx);
                } else {
                    self.loading_item_details.remove(&target_id);
                }
            } else {
                let runtime = self.store.read(cx).runtime().clone();
                let fut = runtime.call_bot_service(cx, move |svc| async move {
                    svc.get_item_detail(BotItemRef::Id(item_id)).await
                });
                self.spawn_item_detail_fetch(target_id, fut, cx);
            }
        }

        cx.notify();
    }

    fn spawn_item_detail_fetch<E, Fut>(
        &self,
        target_id: BotItemId,
        fut: Fut,
        cx: &mut Context<Self>,
    ) where
        E: 'static,
        Fut: Future<Output = Result<BotItemDetail, E>> + 'static,
    {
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

    fn submit_create_item(&mut self, window: &Window, cx: &mut Context<Self>) {
        let title = self.new_item_title.read(cx).text().trim().to_string();

        if title.is_empty() || self.busy {
            return;
        }

        let description = self.new_item_desc.read(cx).text().trim().to_string();

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let bot_id = self.bot_id.clone();
            self.busy = true;
            self.new_item_title
                .update(cx, |input, cx| input.clear(window, cx));
            self.new_item_desc
                .update(cx, |input, cx| input.clear(window, cx));
            self.show_new_item_form = false;
            cx.notify();

            let fut = call_tokio(cx, "remote create bot item failed", async move {
                manager
                    .create_bot_item(host_id, bot_id, title, description)
                    .await
                    .map_err(anyhow::Error::from)
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.item_created_toast")),
                |this, res, cx| {
                    this.busy = false;
                    bump_remote_bot_detail_if_ok(&this.store, res, cx);
                    cx.notify();
                },
                cx,
            );

            return;
        }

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

        self.busy = true;
        self.new_item_title
            .update(cx, |input, cx| input.clear(window, cx));
        self.new_item_desc
            .update(cx, |input, cx| input.clear(window, cx));
        self.show_new_item_form = false;
        cx.notify();

        let fut =
            runtime.call_bot_service(cx, move |svc| async move { svc.create_item(request).await });

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.item_created_toast")),
            |this, _res, cx| {
                this.busy = false;
                cx.notify();
            },
            cx,
        );
    }

    fn submit_item_answer(
        &mut self,
        item_id: BotItemId,
        answer_text: String,
        expected_version: Option<u64>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }

        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            self.busy = true;
            self.answer_input
                .update(cx, |input, cx| input.clear(window, cx));
            cx.notify();

            let fut = call_tokio(cx, "remote answer bot item task failed", async move {
                manager
                    .answer_bot_item(host_id, item_id, answer_text, expected_version)
                    .await
                    .map_err(anyhow::Error::from)
            });

            spawn_bot_mutation(
                &self.overlays,
                fut,
                Some(tr!(cx, "bot.item_answered_toast")),
                |this, res, cx| {
                    this.busy = false;
                    bump_remote_bot_detail_if_ok(&this.store, res, cx);
                    cx.notify();
                },
                cx,
            );

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();
        self.busy = true;
        self.answer_input
            .update(cx, |input, cx| input.clear(window, cx));
        cx.notify();

        let answer_item_id = item_id.clone();

        let fut = runtime.call_bot_service(cx, move |svc| async move {
            svc.answer_item(
                BotItemRef::Id(answer_item_id),
                answer_text,
                expected_version,
            )
            .await
        });

        spawn_bot_mutation(
            &self.overlays,
            fut,
            Some(tr!(cx, "bot.item_answered_toast")),
            move |this, _res, cx| {
                this.busy = false;
                this.item_details.remove(&item_id);
                cx.notify();
            },
            cx,
        );
    }

    fn update_item_status(
        &mut self,
        item_id: BotItemId,
        status: BotItemStatus,
        expected_version: u64,
        cx: &mut Context<Self>,
    ) {
        if let Some(host_id) = self.host_id.clone() {
            let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
                return;
            };

            let fut = call_tokio(
                cx,
                "remote update bot item status task failed",
                async move {
                    manager
                        .update_bot_item_status(host_id, item_id, status, Some(expected_version))
                        .await
                        .map_err(anyhow::Error::from)
                },
            );

            spawn_bot_mutation(
                &self.overlays,
                fut,
                None,
                |this, res, cx| {
                    bump_remote_bot_detail_if_ok(&this.store, res, cx);
                    cx.notify();
                },
                cx,
            );

            return;
        }

        let runtime = self.store.read(cx).runtime().clone();

        let request = UpdateBotItemRequest {
            item_ref: BotItemRef::Id(item_id.clone()),
            expected_version: Some(expected_version),
            title: None,
            description: None,
            done_means: None,
            status: Some(status),
            wait_note: FieldUpdate::Unchanged,
            question: FieldUpdate::Unchanged,
            append_links: Vec::new(),
            comment: None,
            actor_type: BotActorType::Owner,
        };
        let fut =
            runtime.call_bot_service(cx, move |svc| async move { svc.update_item(request).await });

        spawn_bot_mutation(
            &self.overlays,
            fut,
            None,
            move |this, _res, cx| {
                this.item_details.remove(&item_id);
                cx.notify();
            },
            cx,
        );
    }
}

impl Render for BotItemsTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_cache(cx);

        let (bg_panel, accent, fg_primary) = {
            let theme = cx.theme();
            (theme.bg_panel, theme.accent, theme.fg_primary)
        };

        let mut container = v_stack(12.0).w_full();

        if !self.cached_needs_you.is_empty() {
            let needs_you_items = Rc::clone(&self.cached_needs_you);

            let mut pinned = v_stack(8.0)
                .p(px(10.0))
                .surface(8.0, accent.opacity(0.45), bg_panel)
                .child(
                    h_stack(6.0)
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .size(px(14.0))
                                .color(accent),
                        )
                        .child(
                            text_el(12.0, fg_primary, tr!(cx, "bot.item_needs_you_header"))
                                .font_weight(FontWeight::SEMIBOLD),
                        ),
                );

            for item in needs_you_items.iter() {
                pinned = pinned.child(self.render_needs_you_card(item, cx));
            }

            container = container.child(pinned);
        }

        // Filter chips + New Item toggle row.
        let selected_filter_idx = ITEM_FILTERS
            .iter()
            .position(|filter| *filter == self.item_filter)
            .unwrap_or(0);

        let chip_items: Vec<FilterChipItem> = ITEM_FILTERS
            .iter()
            .map(|&filter| {
                let dom_key = filter.map_or("all", BotItemStatus::as_str);
                FilterChipItem::new(
                    format!("bot-item-filter-{dom_key}"),
                    item_filter_label(filter, cx),
                )
            })
            .collect();

        let chips = FilterChipBar::new(chip_items, selected_filter_idx)
            .gap(4.0)
            .on_select(cx.listener(|this, &idx, _window, cx| {
                if let Some(&filter) = ITEM_FILTERS.get(idx)
                    && this.item_filter != filter
                {
                    this.item_filter = filter;
                    cx.notify();
                }
            }));

        let filter_bar = h_between_gap(6.0).flex_wrap().child(chips).child(
            bot_new_toggle_button(
                "bot-item-toggle-new",
                tr!(cx, "bot.item_new"),
                self.show_new_item_form,
            )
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
            container = container.child(bot_empty_state(
                IconName::Kanban,
                tr!(cx, "bot.items_empty"),
            ));
        } else {
            let mut list = v_stack(8.0).w_full();
            for item in items.iter() {
                list = list.child(self.render_item_card(item, cx));
            }
            container = container.child(list);
        }

        container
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

fn format_item_event_summary(
    event_type: BotItemEventType,
    payload: &Value,
    cx: &App,
) -> SharedString {
    match event_type {
        BotItemEventType::Created => tr!(cx, "bot.item_event_created"),
        BotItemEventType::StatusChanged => {
            let status = payload
                .get("to")
                .and_then(|v| v.as_str())
                .unwrap_or("updated");
            tr!(cx, "bot.item_event_status_changed", status = status)
        }
        BotItemEventType::Asked => payload
            .get("ask")
            .and_then(|v| v.as_str())
            .map(|ask| tr!(cx, "bot.item_event_asked", ask = ask))
            .unwrap_or_else(|| tr!(cx, "bot.item_event_asked_owner")),
        BotItemEventType::Answered => payload
            .get("answer")
            .and_then(|v| v.as_str())
            .map(|answer| tr!(cx, "bot.item_event_answered", answer = answer))
            .unwrap_or_else(|| tr!(cx, "bot.item_event_owner_answered")),
        BotItemEventType::Comment => payload
            .get("comment")
            .and_then(|v| v.as_str())
            .map(|comment| SharedString::from(comment.to_string()))
            .unwrap_or_else(|| tr!(cx, "bot.item_event_comment")),
        BotItemEventType::Linked => tr!(cx, "bot.item_event_linked"),
        BotItemEventType::Updated => tr!(cx, "bot.item_event_updated"),
    }
}
