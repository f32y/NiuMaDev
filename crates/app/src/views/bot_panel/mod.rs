//! Auxiliary right-sidebar Bot management panel hosting lazy `Items`,
//! `Automations`, and `Soul & Memory` sub-tabs for a single persistent Bot.

mod automations_tab;
mod items_tab;
mod memory_tab;

use std::fmt::Display;
use std::future::Future;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AnyWindowHandle, AppContext, AsyncApp, Context, Div, Entity, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div, px,
};
use nmd_base::id::BotId;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::{BotRecordPatch, BotSummary};
use nmd_ui::{
    ActiveTheme, Badge, EmptyState, Icon, IconButton, IconName, SegmentOption, SegmentedControl,
    Theme, ToastTone, UiSize, UiTone, tooltip_text,
};

use self::automations_tab::BotAutomationsTab;
use self::items_tab::BotItemsTab;
use self::memory_tab::BotMemoryTab;
use super::ShellOverlayState;
use super::settings_helpers::OverlayToastExt;
use crate::app_state::AppState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BotPanelSubTab {
    Items,
    Automations,
    Memory,
}

impl BotPanelSubTab {
    const fn index(self) -> usize {
        match self {
            Self::Items => 0,
            Self::Automations => 1,
            Self::Memory => 2,
        }
    }

    const fn from_index(idx: usize) -> Self {
        match idx {
            1 => Self::Automations,
            2 => Self::Memory,
            _ => Self::Items,
        }
    }
}

pub(super) fn push_bot_mutation_toast(
    overlays: &WeakEntity<ShellOverlayState>,
    error_detail: Option<String>,
    success_title: Option<SharedString>,
    error_title: SharedString,
    cx: &mut AsyncApp,
) {
    match error_detail {
        None => {
            if let Some(title) = success_title {
                overlays.toast_async(ToastTone::Success, title, None, cx);
            }
        }
        Some(detail) => {
            overlays.toast_err_async(error_title, Some(SharedString::from(detail)), cx);
        }
    }
}

pub(super) fn spawn_bot_mutation<V, T, E, Fut>(
    overlays: &Entity<ShellOverlayState>,
    fut: Fut,
    success_title: Option<SharedString>,
    on_done: impl FnOnce(&mut V, Result<T, &E>, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) where
    V: 'static,
    T: 'static,
    E: Display + 'static,
    Fut: Future<Output = Result<T, E>> + 'static,
{
    let overlays = overlays.downgrade();
    let error_title = tr!(cx, "bot.save_failed");

    cx.spawn(async move |this, cx| {
        let res = fut.await;
        let error_detail = res.as_ref().err().map(ToString::to_string);

        let _ = this.update(cx, |this, cx| match res {
            Ok(value) => on_done(this, Ok(value), cx),
            Err(ref err) => on_done(this, Err(err), cx),
        });

        push_bot_mutation_toast(&overlays, error_detail, success_title, error_title, cx);
    })
    .detach();
}

pub(crate) struct BotPanelView {
    bot_id: BotId,
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    window_handle: AnyWindowHandle,
    active: bool,
    active_tab: BotPanelSubTab,
    summary: Option<BotSummary>,
    last_bots_revision: u64,
    items_tab: Option<Entity<BotItemsTab>>,
    automations_tab: Option<Entity<BotAutomationsTab>>,
    memory_tab: Option<Entity<BotMemoryTab>>,
    _subscriptions: Vec<Subscription>,
}

impl BotPanelView {
    pub(crate) fn new(
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window_handle: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let (summary, last_bots_revision) = {
            let s = store.read(cx);
            (s.bot_summary(&bot_id).cloned(), s.bots_revision())
        };

        let store_sub = cx.observe(&store, |this, _store, cx| {
            if !this.active {
                return;
            }
            if this.sync_summary_from_store(cx) {
                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            if this.active {
                cx.notify();
            }
        });

        Self {
            bot_id,
            store,
            overlays,
            window_handle,
            active: true,
            active_tab: BotPanelSubTab::Items,
            summary,
            last_bots_revision,
            items_tab: None,
            automations_tab: None,
            memory_tab: None,
            _subscriptions: vec![store_sub, theme_sub, locale_sub],
        }
    }

    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }

        self.active = active;
        self.sync_child_active_states(cx);

        if active {
            self.sync_summary_from_store(cx);
            cx.notify();
        }
    }

    fn select_tab(&mut self, next: BotPanelSubTab, cx: &mut Context<Self>) {
        if self.active_tab == next {
            return;
        }

        self.active_tab = next;
        self.sync_child_active_states(cx);
        cx.notify();
    }

    fn sync_child_active_states(&self, cx: &mut Context<Self>) {
        if let Some(tab) = &self.items_tab {
            let active = self.active && self.active_tab == BotPanelSubTab::Items;
            tab.update(cx, |tab, cx| tab.set_active(active, cx));
        }

        if let Some(tab) = &self.automations_tab {
            let active = self.active && self.active_tab == BotPanelSubTab::Automations;
            tab.update(cx, |tab, cx| tab.set_active(active, cx));
        }

        if let Some(tab) = &self.memory_tab {
            let active = self.active && self.active_tab == BotPanelSubTab::Memory;
            tab.update(cx, |tab, cx| tab.set_active(active, cx));
        }
    }

    fn ensure_items_tab(&mut self, cx: &mut Context<Self>) -> Entity<BotItemsTab> {
        if let Some(tab) = &self.items_tab {
            return tab.clone();
        }

        let bot_id = self.bot_id.clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let active = self.active && self.active_tab == BotPanelSubTab::Items;
        let tab = cx.new(|cx| BotItemsTab::new(bot_id, store, overlays, active, cx));
        self.items_tab = Some(tab.clone());

        tab
    }

    fn ensure_automations_tab(&mut self, cx: &mut Context<Self>) -> Entity<BotAutomationsTab> {
        if let Some(tab) = &self.automations_tab {
            return tab.clone();
        }

        let bot_id = self.bot_id.clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let active = self.active && self.active_tab == BotPanelSubTab::Automations;
        let tab = cx.new(|cx| BotAutomationsTab::new(bot_id, store, overlays, active, cx));
        self.automations_tab = Some(tab.clone());

        tab
    }

    fn ensure_memory_tab(&mut self, cx: &mut Context<Self>) -> Entity<BotMemoryTab> {
        if let Some(tab) = &self.memory_tab {
            return tab.clone();
        }

        let bot_id = self.bot_id.clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let window_handle = self.window_handle;
        let active = self.active && self.active_tab == BotPanelSubTab::Memory;
        let tab =
            cx.new(|cx| BotMemoryTab::new(bot_id, store, overlays, window_handle, active, cx));
        self.memory_tab = Some(tab.clone());

        tab
    }

    fn sync_summary_from_store(&mut self, cx: &Context<Self>) -> bool {
        let bots_rev = self.store.read(cx).bots_revision();

        if bots_rev == self.last_bots_revision {
            return false;
        }

        self.last_bots_revision = bots_rev;
        let next_summary = self.store.read(cx).bot_summary(&self.bot_id).cloned();

        if self.summary != next_summary {
            self.summary = next_summary;
            return true;
        }

        false
    }

    fn toggle_paused(&mut self, cx: &mut Context<Self>) {
        let Some(summary) = self.summary.as_ref() else {
            return;
        };

        let next_paused = !summary.bot.paused;
        let runtime = self.store.read(cx).runtime().clone();
        let patch = BotRecordPatch {
            paused: Some(next_paused),
            ..BotRecordPatch::default()
        };
        let fut = runtime.update_bot(self.bot_id.clone(), patch, cx);

        spawn_bot_mutation(&self.overlays, fut, None, |_this, _res, _cx| {}, cx);
    }

    fn render_header(&self, summary: &BotSummary, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let bot = &summary.bot;
        let bot_id_edit = bot.id.clone();
        let bot_id_reveal = bot.id.clone();
        let overlays_edit = self.overlays.clone();
        let store_reveal = self.store.clone();

        let avatar = if let Some(emoji) = bot
            .avatar_emoji
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(24.0))
                .rounded(px(6.0))
                .bg(theme.bg_control)
                .text_size(px(14.0))
                .child(SharedString::from(emoji.to_string()))
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(24.0))
                .rounded(px(6.0))
                .bg(theme.accent_soft)
                .child(Icon::new(IconName::Bot).size(px(14.0)).color(theme.accent))
                .into_any_element()
        };

        let status_badge = if bot.paused {
            Badge::new(tr!(cx, "bot.status_paused")).tone(UiTone::Neutral)
        } else {
            Badge::new(tr!(cx, "bot.status_active")).tone(UiTone::Ok)
        };

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .flex_1()
                    .min_w_0()
                    .child(avatar)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.fg_primary)
                                            .truncate()
                                            .child(SharedString::from(bot.name.clone())),
                                    )
                                    .child(status_badge),
                            )
                            .when_some(summary.specialty_preview.clone(), |el, preview| {
                                el.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.fg_muted)
                                        .truncate()
                                        .child(SharedString::from(preview)),
                                )
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .flex_shrink_0()
                    .child(
                        IconButton::new(
                            "bot-panel-pause-toggle",
                            if bot.paused {
                                IconName::Play
                            } else {
                                IconName::Square
                            },
                        )
                        .size(UiSize::Xs)
                        .ghost()
                        .tooltip(tooltip_text(if bot.paused {
                            tr!(cx, "bot.resume")
                        } else {
                            tr!(cx, "bot.pause")
                        }))
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.toggle_paused(cx);
                        })),
                    )
                    .child(
                        IconButton::new("bot-panel-edit", IconName::Pencil)
                            .size(UiSize::Xs)
                            .ghost()
                            .tooltip(tooltip_text(tr!(cx, "bot.edit")))
                            .on_click(move |_ev, _window, cx| {
                                overlays_edit.update(cx, |overlays, cx| {
                                    overlays.open_edit_bot(bot_id_edit.clone(), cx);
                                });
                            }),
                    )
                    .child(
                        IconButton::new("bot-panel-open-home", IconName::FolderOpen)
                            .size(UiSize::Xs)
                            .ghost()
                            .tooltip(tooltip_text(tr!(cx, "bot.open_home_folder")))
                            .on_click(move |_ev, _window, cx| {
                                if let Some(dir) =
                                    store_reveal.read(cx).bot_home_dir(&bot_id_reveal)
                                {
                                    cx.open_with_system(&dir);
                                }
                            }),
                    ),
            )
    }
}

impl Render for BotPanelView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(summary) = self.summary.clone() else {
            return div()
                .flex()
                .items_center()
                .justify_center()
                .size_full()
                .p(px(16.0))
                .child(EmptyState::new(IconName::Bot, tr!(cx, "bot.empty")))
                .into_any_element();
        };

        let body: AnyElement = match self.active_tab {
            BotPanelSubTab::Items => self.ensure_items_tab(cx).into_any_element(),
            BotPanelSubTab::Automations => self.ensure_automations_tab(cx).into_any_element(),
            BotPanelSubTab::Memory => self.ensure_memory_tab(cx).into_any_element(),
        };

        let bg_canvas = cx.theme().bg_canvas;
        let border_subtle = cx.theme().border_subtle;
        let this_tab = cx.entity().clone();
        let needs_you_count = summary.needs_you_count;

        let items_label = if needs_you_count > 0 {
            SharedString::from(format!("{} ({needs_you_count})", tr!(cx, "bot.tab_items")))
        } else {
            tr!(cx, "bot.tab_items")
        };

        let options = vec![
            SegmentOption::with_icon(IconName::Kanban, items_label),
            SegmentOption::with_icon(IconName::Clock, tr!(cx, "bot.tab_automations")),
            SegmentOption::with_icon(IconName::FileText, tr!(cx, "bot.tab_memory")),
        ];

        let tab_bar = div()
            .px(px(12.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(border_subtle)
            .child(
                SegmentedControl::new(
                    format!("bot-panel-subtabs-{}", self.bot_id.as_str()),
                    options,
                    self.active_tab.index(),
                )
                .compact(true)
                .on_select(move |&idx, _window, cx| {
                    let next = BotPanelSubTab::from_index(idx);

                    this_tab.update(cx, |this, cx| {
                        this.select_tab(next, cx);
                    });
                }),
            );

        let header = self.render_header(&summary, cx);

        div()
            .id(SharedString::from(format!(
                "bot-panel-view-{}",
                self.bot_id.as_str()
            )))
            .flex()
            .flex_col()
            .size_full()
            .bg(bg_canvas)
            .child(header)
            .child(tab_bar)
            .child(
                div()
                    .id(SharedString::from(format!(
                        "bot-panel-body-scroll-{}",
                        self.bot_id.as_str()
                    )))
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .p(px(12.0))
                    .child(body),
            )
            .into_any_element()
    }
}
