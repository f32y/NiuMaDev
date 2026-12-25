//! Auxiliary right-sidebar Bot management panel hosting `Items`, `Automations`,
//! and `Soul & Memory` sub-tabs for a single persistent Bot.

mod automations_tab;
mod items_tab;
mod memory_tab;

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyWindowHandle, AppContext, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px,
};
use nmd_base::id::{BotAutomationId, BotId, BotItemId};
use nmd_bot::BotItemDetail;
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::bot::{
    BotAutomationRecord, BotAutomationRunRecord, BotItemRecord, BotItemStatus,
    BotMemoryHistoryEntry, BotRecordPatch, BotSummary,
};
use nmd_ui::{
    ActiveTheme, Badge, EmptyState, Icon, IconButton, IconName, SegmentOption, SegmentedControl,
    TextAreaView, TextInputView, Theme, ToastTone, UiSize, UiTone, tooltip_text,
};

use super::ShellOverlayState;
use crate::app_state::AppState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BotPanelSubTab {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AutomationPresetChoice {
    Hourly,
    Daily,
    Weekdays,
    Weekly,
    Cron,
    Once,
}

impl AutomationPresetChoice {
    pub(super) const ALL: [Self; 6] = [
        Self::Hourly,
        Self::Daily,
        Self::Weekdays,
        Self::Weekly,
        Self::Cron,
        Self::Once,
    ];

    pub(super) const fn index(self) -> usize {
        match self {
            Self::Hourly => 0,
            Self::Daily => 1,
            Self::Weekdays => 2,
            Self::Weekly => 3,
            Self::Cron => 4,
            Self::Once => 5,
        }
    }

    pub(super) const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Hourly,
            1 => Self::Daily,
            2 => Self::Weekdays,
            3 => Self::Weekly,
            4 => Self::Cron,
            _ => Self::Once,
        }
    }
}

pub(crate) struct BotPanelView {
    pub(super) bot_id: BotId,
    pub(super) store: Entity<AppState>,
    pub(super) overlays: Entity<ShellOverlayState>,
    pub(super) window_handle: AnyWindowHandle,
    active: bool,
    active_tab: BotPanelSubTab,
    summary: Option<BotSummary>,
    last_bots_revision: u64,
    last_items_revision: u64,
    last_automations_revision: u64,

    // Cached derived Items view model keyed by `(bot_items_revision, item_filter)`.
    pub(super) item_filter: Option<BotItemStatus>,
    cached_items_key: (u64, Option<BotItemStatus>),
    pub(super) cached_needs_you: Rc<[BotItemRecord]>,
    pub(super) cached_filtered_items: Rc<[BotItemRecord]>,
    pub(super) show_new_item_form: bool,
    pub(super) new_item_title: Entity<TextInputView>,
    pub(super) new_item_desc: Entity<TextInputView>,
    pub(super) answering_item_id: Option<BotItemId>,
    pub(super) answer_input: Entity<TextInputView>,
    pub(super) expanded_keys: HashSet<SharedString>,
    pub(super) item_details: HashMap<BotItemId, BotItemDetail>,
    pub(super) loading_item_details: HashSet<BotItemId>,
    pub(super) item_busy: bool,

    // Cached derived Automations view model keyed by `bot_automations_revision`.
    cached_automations_key: u64,
    pub(super) cached_automations: Rc<[BotAutomationRecord]>,
    pub(super) cached_runs_by_auto: HashMap<BotAutomationId, Rc<[BotAutomationRunRecord]>>,
    pub(super) show_new_automation_form: bool,
    pub(super) new_auto_name: Entity<TextInputView>,
    pub(super) new_auto_prompt: Entity<TextAreaView>,
    pub(super) new_auto_preset: AutomationPresetChoice,
    pub(super) new_auto_hour: Entity<TextInputView>,
    pub(super) new_auto_minute: Entity<TextInputView>,
    pub(super) new_auto_weekday: Entity<TextInputView>,
    pub(super) new_auto_cron: Entity<TextInputView>,
    pub(super) new_auto_once_mins: Entity<TextInputView>,
    pub(super) new_auto_precheck: Entity<TextInputView>,
    pub(super) new_auto_use_home_chat: bool,
    pub(super) automation_busy: bool,

    // Soul & Memory sub-tab state (loaded asynchronously via Tokio).
    pub(super) soul_editor: Entity<TextAreaView>,
    pub(super) memory_editor: Entity<TextAreaView>,
    pub(super) memory_history: Vec<BotMemoryHistoryEntry>,
    pub(super) memory_loaded: bool,
    pub(super) memory_loading: bool,
    pub(super) memory_saving: bool,
    pub(super) memory_load_error: Option<String>,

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
        let (
            summary,
            last_bots_revision,
            last_items_revision,
            last_automations_revision,
            bot_items_store,
            bot_automations_store,
        ) = {
            let s = store.read(cx);
            let items_store = s.bot_items_store().clone();
            let auto_store = s.bot_automations_store().clone();

            (
                s.bot_summary(&bot_id).cloned(),
                s.bots_revision(),
                items_store.read(cx).revision(),
                auto_store.read(cx).revision(),
                items_store,
                auto_store,
            )
        };

        let new_item_title =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.item_title_placeholder")));
        let new_item_desc =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.item_desc_placeholder")));
        let answer_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "bot.item_answer_placeholder")));
        let new_auto_name = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_name_placeholder"))
        });

        let new_auto_prompt = cx.new(|cx| {
            TextAreaView::new(cx)
                .placeholder(tr!(cx, "bot.automation_prompt_placeholder"))
                .min_lines(2)
                .max_lines(5)
        });

        let new_auto_hour = cx.new(|cx| TextInputView::new(cx).placeholder("9"));
        let new_auto_minute = cx.new(|cx| TextInputView::new(cx).placeholder("0"));
        let new_auto_weekday = cx.new(|cx| TextInputView::new(cx).placeholder("1"));
        let new_auto_cron = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_cron_placeholder"))
        });
        let new_auto_once_mins = cx.new(|cx| TextInputView::new(cx).placeholder("30"));
        let new_auto_precheck = cx.new(|cx| {
            TextInputView::new(cx).placeholder(tr!(cx, "bot.automation_precheck_placeholder"))
        });
        let soul_editor = cx.new(|cx| TextAreaView::new(cx).min_lines(5).max_lines(14));
        let memory_editor = cx.new(|cx| TextAreaView::new(cx).min_lines(6).max_lines(16));

        let store_sub = cx.observe(&store, |this, _store, cx| {
            if !this.active {
                return;
            }
            if this.sync_from_store(cx) {
                cx.notify();
            }
        });

        let items_sub = cx.observe(&bot_items_store, |this, _items, cx| {
            if !this.active {
                return;
            }
            if this.sync_from_store(cx) {
                cx.notify();
            }
        });

        let automations_sub = cx.observe(&bot_automations_store, |this, _autos, cx| {
            if !this.active {
                return;
            }
            if this.sync_from_store(cx) {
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

        let mut view = Self {
            bot_id,
            store,
            overlays,
            window_handle,
            active: true,
            active_tab: BotPanelSubTab::Items,
            summary,
            last_bots_revision,
            last_items_revision,
            last_automations_revision,
            item_filter: None,
            cached_items_key: (u64::MAX, None),
            cached_needs_you: Rc::from([]),
            cached_filtered_items: Rc::from([]),
            show_new_item_form: false,
            new_item_title,
            new_item_desc,
            answering_item_id: None,
            answer_input,
            expanded_keys: HashSet::new(),
            item_details: HashMap::new(),
            loading_item_details: HashSet::new(),
            item_busy: false,
            cached_automations_key: u64::MAX,
            cached_automations: Rc::from([]),
            cached_runs_by_auto: HashMap::new(),
            show_new_automation_form: false,
            new_auto_name,
            new_auto_prompt,
            new_auto_preset: AutomationPresetChoice::Daily,
            new_auto_hour,
            new_auto_minute,
            new_auto_weekday,
            new_auto_cron,
            new_auto_once_mins,
            new_auto_precheck,
            new_auto_use_home_chat: false,
            automation_busy: false,
            soul_editor,
            memory_editor,
            memory_history: Vec::new(),
            memory_loaded: false,
            memory_loading: false,
            memory_saving: false,
            memory_load_error: None,
            _subscriptions: vec![store_sub, items_sub, automations_sub, theme_sub, locale_sub],
        };
        view.ensure_items_cache(cx);
        view.ensure_automations_cache(cx);

        view
    }

    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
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
        let (bots_rev, items_rev, auto_rev) = {
            let s = self.store.read(cx);
            (
                s.bots_revision(),
                s.bot_items_revision(cx),
                s.bot_automations_revision(cx),
            )
        };

        if bots_rev == self.last_bots_revision
            && items_rev == self.last_items_revision
            && auto_rev == self.last_automations_revision
        {
            return false;
        }

        let mut changed = false;

        if bots_rev != self.last_bots_revision {
            self.last_bots_revision = bots_rev;
            let next_summary = self.store.read(cx).bot_summary(&self.bot_id).cloned();
            if self.summary != next_summary {
                self.summary = next_summary;
                changed = true;
            }
        }

        if items_rev != self.last_items_revision {
            self.last_items_revision = items_rev;
            if self.ensure_items_cache(cx) {
                changed = true;
            }
        }

        if auto_rev != self.last_automations_revision {
            self.last_automations_revision = auto_rev;
            if self.ensure_automations_cache(cx) {
                changed = true;
            }
        }

        changed
    }

    pub(super) fn ensure_items_cache(&mut self, cx: &Context<Self>) -> bool {
        let key = (self.last_items_revision, self.item_filter);

        if self.cached_items_key == key {
            return false;
        }

        self.cached_items_key = key;
        let snapshot = self.store.read(cx).bot_items(cx);
        let mut needs_you = Vec::new();
        let mut filtered = Vec::new();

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

    pub(super) fn ensure_automations_cache(&mut self, cx: &Context<Self>) -> bool {
        if self.cached_automations_key == self.last_automations_revision {
            return false;
        }

        self.cached_automations_key = self.last_automations_revision;
        let snapshot = self.store.read(cx).bot_automations(cx);

        let next_automations: Vec<BotAutomationRecord> = snapshot
            .automations
            .iter()
            .filter(|auto| auto.bot_id == self.bot_id)
            .cloned()
            .collect();

        let mut grouped_runs: HashMap<BotAutomationId, Vec<BotAutomationRunRecord>> =
            HashMap::new();

        for run in &snapshot.recent_runs {
            if run.bot_id == self.bot_id {
                grouped_runs
                    .entry(run.automation_id.clone())
                    .or_default()
                    .push(run.clone());
            }
        }

        let next_runs: HashMap<BotAutomationId, Rc<[BotAutomationRunRecord]>> = grouped_runs
            .into_iter()
            .map(|(id, runs)| (id, Rc::from(runs)))
            .collect();
        let changed = self.cached_automations.as_ref() != next_automations.as_slice()
            || self.cached_runs_by_auto != next_runs;

        if changed {
            self.cached_automations = Rc::from(next_automations);
            self.cached_runs_by_auto = next_runs;
        }

        changed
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
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |_this, cx| {
            if let Err(err) = fut.await {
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
        self.ensure_items_cache(cx);
        self.ensure_automations_cache(cx);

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

        let bg_canvas = cx.theme().bg_canvas;
        let border_subtle = cx.theme().border_subtle;
        let this_tab = cx.entity().clone();
        let needs_you_count = self.cached_needs_you.len();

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
                        if this.active_tab != next {
                            this.active_tab = next;
                            if next == BotPanelSubTab::Memory && !this.memory_loaded {
                                this.load_memory_files(cx);
                            }
                            cx.notify();
                        }
                    });
                }),
            );

        let body = match self.active_tab {
            BotPanelSubTab::Items => self.render_items_tab(cx).into_any_element(),
            BotPanelSubTab::Automations => self.render_automations_tab(cx).into_any_element(),
            BotPanelSubTab::Memory => self.render_memory_tab(cx).into_any_element(),
        };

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
