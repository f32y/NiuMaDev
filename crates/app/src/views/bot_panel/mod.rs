//! Auxiliary right-sidebar Bot management panel hosting lazy `Items`,
//! `Automations`, and `Soul & Memory` sub-tabs for a single persistent Bot.

mod automations_tab;
mod items_tab;
mod memory_tab;

use std::array;
use std::fmt::Display;
use std::future::Future;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, AsyncApp, Context, Div, Entity, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle, SharedString, Styled,
    Subscription, WeakEntity, Window, div, px,
};
use nmd_base::id::{BotId, ChatId, ProviderId};
use nmd_i18n::tr;
use nmd_protocol::bot::BotSummary;
use nmd_ui::{
    ActiveTheme, Badge, Button, EmptyState, FormField, Icon, IconButton, IconName, PaneHeaderBar,
    ScrollArea, SegmentOption, SegmentedControl, StyledExt, TextInputView, ToastTone, UiSize,
    UiTone, center_box, h_stack, text_el, tooltip_text, v_flex, v_stack,
};

use self::automations_tab::BotAutomationsTab;
use self::items_tab::BotItemsTab;
use self::memory_tab::BotMemoryTab;
use crate::app_state::AppState;
use crate::views::ShellOverlayState;
use crate::views::app_actions::{AppActions, open_bot_home_dir};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::observe_active_theme_locale;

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

pub(super) fn bot_card(gap_px: f32, cx: &App) -> Div {
    let theme = cx.theme();

    v_stack(gap_px)
        .p(px(10.0))
        .surface(8.0, theme.border_subtle, theme.bg_panel)
}

pub(super) fn bot_card_section(title: SharedString, cx: &App) -> Div {
    let theme = cx.theme();

    v_stack(4.0)
        .mt(px(4.0))
        .pt(px(6.0))
        .border_t_1()
        .border_color(theme.border_subtle)
        .child(text_el(11.0, theme.fg_muted, title).font_weight(FontWeight::MEDIUM))
}

pub(super) fn bot_labeled_field(
    label: SharedString,
    input: Entity<TextInputView>,
    flex_grow: bool,
) -> Div {
    let field = div().child(FormField::new(label, input).compact());

    if flex_grow { field.flex_1() } else { field }
}

pub(super) fn bot_new_toggle_button(
    id: &'static str,
    label: SharedString,
    is_open: bool,
) -> Button {
    Button::new(id, label)
        .size(UiSize::Xs)
        .secondary()
        .icon(if is_open { IconName::X } else { IconName::Plus })
}

/// Returns enabled providers as `(id, display_name)` pairs for Bot provider selectors, falling
/// back to all configured providers when none are currently marked enabled.
pub(crate) fn selectable_bot_providers(store: &AppState) -> Vec<(ProviderId, String)> {
    let mut list: Vec<(ProviderId, String)> = store
        .providers()
        .iter()
        .filter(|provider| provider.enabled)
        .map(|provider| (provider.id.clone(), provider.name.clone()))
        .collect();

    if list.is_empty() {
        list = store
            .providers()
            .iter()
            .map(|provider| (provider.id.clone(), provider.name.clone()))
            .collect();
    }

    list
}

pub(super) fn bot_open_chat_button(
    id: SharedString,
    chat_id: ChatId,
    store: Entity<AppState>,
    cx: &App,
) -> Button {
    Button::new(id, tr!(cx, "bot.item_open_chat"))
        .size(UiSize::Xs)
        .ghost()
        .on_click(move |_ev, _window, cx| {
            store.update(cx, |store, cx| {
                store.select_chat(&chat_id, cx);
            });
        })
}

/// Renders a bot's emoji or fallback `Bot` icon, either inside a 24px header tile or inline
/// at 16px for sidebar tree rows.
pub(crate) fn render_bot_avatar(
    avatar_emoji: Option<&str>,
    active: bool,
    tile: bool,
    theme: &nmd_ui::Theme,
) -> AnyElement {
    let trimmed = avatar_emoji.map(str::trim).filter(|s| !s.is_empty());

    if tile {
        if let Some(emoji) = trimmed {
            center_box()
                .size(px(24.0))
                .rounded(px(6.0))
                .bg(theme.bg_control)
                .text_size(px(14.0))
                .flex_shrink_0()
                .child(SharedString::from(emoji.to_string()))
                .into_any_element()
        } else {
            center_box()
                .size(px(24.0))
                .rounded(px(6.0))
                .bg(theme.accent_soft)
                .flex_shrink_0()
                .child(Icon::new(IconName::Bot).size(px(14.0)).color(theme.accent))
                .into_any_element()
        }
    } else if let Some(emoji) = trimmed {
        center_box()
            .size(px(16.0))
            .text_size(px(13.0))
            .flex_shrink_0()
            .child(SharedString::from(emoji.to_string()))
            .into_any_element()
    } else {
        center_box()
            .size(px(16.0))
            .flex_shrink_0()
            .child(Icon::new(IconName::Bot).size(px(15.0)).color(if active {
                theme.accent
            } else {
                theme.fg_muted
            }))
            .into_any_element()
    }
}

pub(super) fn bot_empty_state(icon: IconName, label: SharedString) -> EmptyState {
    EmptyState::new(icon, label).compact()
}

pub(super) fn observe_active_bot_store<V: 'static, S: 'static>(
    store: &Entity<S>,
    is_active: fn(&V) -> bool,
    sync: fn(&mut V, &Context<V>) -> bool,
    cx: &mut Context<V>,
) -> Vec<Subscription> {
    let store_sub = cx.observe(store, move |this, _store, cx| {
        if !is_active(this) {
            return;
        }
        if sync(this, cx) {
            cx.notify();
        }
    });

    let [theme_sub, locale_sub] = observe_active_theme_locale(cx, is_active);
    vec![store_sub, theme_sub, locale_sub]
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
    tab_scroll_handles: [ScrollHandle; 3],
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

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this: &Self| this.active);
        let subscriptions = vec![store_sub, theme_sub, locale_sub];

        let mut panel = Self {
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
            tab_scroll_handles: array::from_fn(|_| ScrollHandle::new()),
            _subscriptions: subscriptions,
        };

        if panel.summary.is_some() {
            panel.ensure_active_tab(cx);
        }

        panel
    }

    pub(crate) fn set_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }

        self.active = active;
        self.sync_child_active_states(cx);

        if active {
            self.sync_summary_from_store(cx);
            if self.summary.is_some() {
                self.ensure_active_tab(cx);
            }
            cx.notify();
        }
    }

    fn select_tab(&mut self, next: BotPanelSubTab, cx: &mut Context<Self>) {
        if self.active_tab == next {
            return;
        }

        self.active_tab = next;

        if self.summary.is_some() {
            self.ensure_active_tab(cx);
        }

        self.sync_child_active_states(cx);
        cx.notify();
    }

    fn ensure_active_tab(&mut self, cx: &mut Context<Self>) {
        match self.active_tab {
            BotPanelSubTab::Items => {
                let _ = self.ensure_items_tab(cx);
            }
            BotPanelSubTab::Automations => {
                let _ = self.ensure_automations_tab(cx);
            }
            BotPanelSubTab::Memory => {
                let _ = self.ensure_memory_tab(cx);
            }
        }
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

    fn sync_summary_from_store(&mut self, cx: &mut Context<Self>) -> bool {
        let bots_rev = self.store.read(cx).bots_revision();

        if bots_rev == self.last_bots_revision {
            return false;
        }

        self.last_bots_revision = bots_rev;
        let next_summary = self.store.read(cx).bot_summary(&self.bot_id).cloned();

        if self.summary != next_summary {
            self.summary = next_summary;
            if self.summary.is_some() {
                self.ensure_active_tab(cx);
            }
            return true;
        }

        false
    }

    fn toggle_paused(&mut self, cx: &mut Context<Self>) {
        let Some(summary) = self.summary.as_ref() else {
            return;
        };

        let next_paused = !summary.bot.paused;

        AppActions::new(&self.store, &self.overlays, cx)
            .toggle_bot_paused(self.bot_id.clone(), next_paused);
    }

    fn render_header(&self, summary: &BotSummary, cx: &mut Context<Self>) -> PaneHeaderBar {
        let theme = cx.theme();
        let bot = &summary.bot;
        let bot_id_edit = bot.id.clone();
        let bot_id_reveal = bot.id.clone();
        let overlays_edit = self.overlays.clone();
        let store_reveal = self.store.clone();

        let avatar = render_bot_avatar(bot.avatar_emoji.as_deref(), true, true, theme);

        let status_badge = if bot.paused {
            Badge::new(tr!(cx, "bot.status_paused")).tone(UiTone::Neutral)
        } else {
            Badge::new(tr!(cx, "bot.status_active")).tone(UiTone::Ok)
        };

        let leading = h_stack(8.0).flex_min_w_0().child(avatar).child(
            v_flex()
                .min_w_0()
                .child(
                    h_stack(6.0)
                        .child(
                            text_el(13.0, theme.fg_primary, SharedString::from(bot.name.clone()))
                                .font_weight(FontWeight::SEMIBOLD)
                                .truncate(),
                        )
                        .child(status_badge),
                )
                .when_some(summary.specialty_preview.clone(), |el, preview| {
                    el.child(text_el(11.0, theme.fg_muted, SharedString::from(preview)).truncate())
                }),
        );

        let trailing = h_stack(4.0)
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
                        open_bot_home_dir(&store_reveal, &bot_id_reveal, cx);
                    }),
            );

        PaneHeaderBar::new()
            .auto_height()
            .padding(12.0, 10.0)
            .leading(leading)
            .trailing(trailing)
    }
}

impl Render for BotPanelView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(summary) = self.summary.clone() else {
            return EmptyState::new(IconName::Bot, tr!(cx, "bot.empty"))
                .fill_parent()
                .into_any_element();
        };

        let body: AnyElement = match self.active_tab {
            BotPanelSubTab::Items => self
                .items_tab
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            BotPanelSubTab::Automations => self
                .automations_tab
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
            BotPanelSubTab::Memory => self
                .memory_tab
                .clone()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element),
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
            .flex_shrink_0()
            .pad_xy(12.0, 8.0)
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
        let tab_idx = self.active_tab.index();
        let body_scroll_id = SharedString::from(format!(
            "bot-panel-body-scroll-{}-{tab_idx}",
            self.bot_id.as_str(),
        ));

        v_flex()
            .id(SharedString::from(format!(
                "bot-panel-view-{}",
                self.bot_id.as_str()
            )))
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .bg(bg_canvas)
            .child(header)
            .child(tab_bar)
            .child(
                ScrollArea::new(body_scroll_id, self.tab_scroll_handles[tab_idx].clone())
                    .debug_selector(|| "bot-panel-body-scroll".to_string())
                    .p(px(12.0))
                    .child(body),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui::TestAppContext;
    use nmd_base::id::{BotAutomationId, BotId, BotItemId, ProviderId, WorkspaceId};
    use nmd_protocol::bot::{
        BotAutomationRecord, BotAutomationSchedule, BotAutomationTargetMode,
        BotAutomationsSnapshot, BotCatalogSnapshot, BotItemRecord, BotItemStatus, BotItemsSnapshot,
        BotRecord, BotSummary,
    };
    use serde_json::json;

    use super::{BotPanelSubTab, BotPanelView};
    use crate::views::test_support::PanelTestHarness;

    #[gpui::test]
    async fn bot_panel_instantiates_tabs_lazily_and_isolates_domain_store_updates(
        cx: &mut TestAppContext,
    ) {
        let bot_id = BotId::from("bot-lazy-test");
        let bot_id_for_panel = bot_id.clone();

        let harness = PanelTestHarness::mount(cx, move |store, overlays, window, cx| {
            let summary = BotSummary {
                bot: BotRecord {
                    id: bot_id_for_panel.clone(),
                    name: "Lazy Bot".to_string(),
                    slug: "lazy-bot".to_string(),
                    workspace_id: WorkspaceId::from("ws-lazy-bot"),
                    provider_id: ProviderId::from("claude"),
                    model_override: None,
                    thought_level_override: None,
                    permission_mode: None,
                    avatar_emoji: None,
                    avatar_color: None,
                    home_chat_id: None,
                    first_run: false,
                    paused: false,
                    sort_order: 0,
                    config: json!({}),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                },
                specialty_preview: Some("Automation".to_string()),
                needs_you_count: 0,
                active_run_count: 0,
            };

            store.update(cx, |s, cx| {
                s.apply_bot_catalog(
                    Arc::new(BotCatalogSnapshot {
                        bots: vec![summary],
                    }),
                    cx,
                );
            });

            BotPanelView::new(
                bot_id_for_panel,
                store,
                overlays,
                window.window_handle(),
                cx,
            )
        });

        let (has_items, has_autos, has_memory) =
            harness.panel.read_with(harness.visual_cx, |p, _| {
                (
                    p.items_tab.is_some(),
                    p.automations_tab.is_some(),
                    p.memory_tab.is_some(),
                )
            });
        assert!(has_items, "initial Items tab must mount on first render");
        assert!(
            !has_autos && !has_memory,
            "unvisited Automations and Memory tabs must stay lazy"
        );

        let panel_notifies = Rc::new(Cell::new(0usize));
        let panel_notifies_c = Rc::clone(&panel_notifies);
        let store_notifies = Rc::new(Cell::new(0usize));
        let store_notifies_c = Rc::clone(&store_notifies);

        let _subs = harness.visual_cx.update(|_window, cx| {
            let panel_sub = cx.observe(&harness.panel, move |_, _| {
                panel_notifies_c.set(panel_notifies_c.get() + 1);
            });
            let store_sub = cx.observe(&harness.store, move |_, _| {
                store_notifies_c.set(store_notifies_c.get() + 1);
            });

            (panel_sub, store_sub)
        });

        let (items_store, auto_store) = harness.store.read_with(harness.visual_cx, |s, _| {
            (
                s.bot_items_store().clone(),
                s.bot_automations_store().clone(),
            )
        });

        items_store.update(harness.visual_cx, |s, cx| {
            s.apply_snapshot(
                Arc::new(BotItemsSnapshot {
                    items: vec![BotItemRecord {
                        id: BotItemId::from("item-1"),
                        bot_id: bot_id.clone(),
                        number: 1,
                        origin_chat_id: None,
                        title: "Check status".to_string(),
                        description: String::new(),
                        done_means: String::new(),
                        status: BotItemStatus::Planned,
                        wait_note: None,
                        question: None,
                        links: Vec::new(),
                        version: 1,
                        last_activity_at_ms: 200,
                        created_at_ms: 200,
                        updated_at_ms: 200,
                    }],
                }),
                cx,
            );
        });

        auto_store.update(harness.visual_cx, |s, cx| {
            s.apply_snapshot(
                Arc::new(BotAutomationsSnapshot {
                    automations: vec![BotAutomationRecord {
                        id: BotAutomationId::from("auto-1"),
                        bot_id: bot_id.clone(),
                        name: "Daily report".to_string(),
                        prompt: "Report".to_string(),
                        schedule: BotAutomationSchedule::Daily { hour: 9, minute: 0 },
                        timezone: None,
                        target_mode: BotAutomationTargetMode::NewChat,
                        precheck: None,
                        pipeline: None,
                        enabled: true,
                        once: false,
                        missed_run_grace_ms: 60_000,
                        next_run_at_ms: Some(1_000),
                        last_run_at_ms: None,
                        created_at_ms: 100,
                        updated_at_ms: 100,
                    }],
                    recent_runs: Vec::new(),
                }),
                cx,
            );
        });

        harness.visual_cx.run_until_parked();

        assert_eq!(
            store_notifies.get(),
            0,
            "narrow bot item/automation updates must not notify AppState"
        );
        assert_eq!(
            panel_notifies.get(),
            0,
            "narrow bot item/automation updates must not redraw BotPanelView shell"
        );

        harness.panel.update(harness.visual_cx, |panel, cx| {
            panel.select_tab(BotPanelSubTab::Automations, cx);
        });
        harness.visual_cx.run_until_parked();

        assert!(
            harness
                .panel
                .read_with(harness.visual_cx, |p, _| p.automations_tab.is_some()),
            "visiting Automations tab must initialize it lazily"
        );
        assert!(
            harness
                .panel
                .read_with(harness.visual_cx, |p, _| p.memory_tab.is_none()),
            "Memory tab must remain uninitialized until visited"
        );
    }

    #[gpui::test]
    async fn bot_panel_body_scrolls_overflowing_items_via_wheel_and_scrollbar(
        cx: &mut TestAppContext,
    ) {
        use gpui::{
            Modifiers, MouseButton, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase, point, px,
        };

        let bot_id = BotId::from("bot-scroll-test");
        let bot_id_for_panel = bot_id.clone();

        let harness = PanelTestHarness::mount(cx, move |store, overlays, window, cx| {
            let summary = BotSummary {
                bot: BotRecord {
                    id: bot_id_for_panel.clone(),
                    name: "Scrollable Bot".to_string(),
                    slug: "scrollable-bot".to_string(),
                    workspace_id: WorkspaceId::from("ws-scroll-bot"),
                    provider_id: ProviderId::from("claude"),
                    model_override: None,
                    thought_level_override: None,
                    permission_mode: None,
                    avatar_emoji: None,
                    avatar_color: None,
                    home_chat_id: None,
                    first_run: false,
                    paused: false,
                    sort_order: 0,
                    config: json!({}),
                    created_at_ms: 100,
                    updated_at_ms: 100,
                },
                specialty_preview: Some("Overflow test".to_string()),
                needs_you_count: 0,
                active_run_count: 0,
            };

            let items: Vec<BotItemRecord> = (1..=25)
                .map(|num| BotItemRecord {
                    id: BotItemId::from(format!("item-{num}")),
                    bot_id: bot_id_for_panel.clone(),
                    number: num,
                    origin_chat_id: None,
                    title: format!("Long bot management task item #{num}"),
                    description: "Detailed task description to make the card tall enough to overflow the right-sidebar management panel.".to_string(),
                    done_means: String::new(),
                    status: BotItemStatus::Planned,
                    wait_note: None,
                    question: None,
                    links: Vec::new(),
                    version: 1,
                    last_activity_at_ms: 200 + num,
                    created_at_ms: 200,
                    updated_at_ms: 200,
                })
                .collect();

            store.update(cx, |s, cx| {
                s.apply_bot_catalog(
                    Arc::new(BotCatalogSnapshot {
                        bots: vec![summary],
                    }),
                    cx,
                );

                s.bot_items_store().update(cx, |items_store, cx| {
                    items_store.apply_snapshot(Arc::new(BotItemsSnapshot { items }), cx);
                });
            });

            BotPanelView::new(
                bot_id_for_panel,
                store,
                overlays,
                window.window_handle(),
                cx,
            )
        });

        let viewport_h = f32::from(
            harness
                .visual_cx
                .update(|window, _| window.viewport_size().height),
        );

        let scroll_bounds = harness
            .visual_cx
            .debug_bounds("bot-panel-body-scroll")
            .expect("bot panel body scroll container must be mounted");
        let first_before = harness
            .visual_cx
            .debug_bounds("bot-item-header-item-1")
            .expect("first bot item card must be mounted");

        assert!(
            f32::from(scroll_bounds.size.height) > 100.0
                && f32::from(scroll_bounds.size.height) < viewport_h,
            "bot-panel-body-scroll must clamp inside panel below header & tab bar (got {}, viewport={})",
            f32::from(scroll_bounds.size.height),
            viewport_h
        );

        // 1. Wheel scrolling over the body moves content upward.
        harness.visual_cx.simulate_event(ScrollEvent {
            position: scroll_bounds.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-240.0))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::default(),
        });

        harness.visual_cx.run_until_parked();

        let first_after_wheel = harness
            .visual_cx
            .debug_bounds("bot-item-header-item-1")
            .expect("first bot item bounds after wheel");

        assert!(
            f32::from(first_after_wheel.origin.y) < f32::from(first_before.origin.y) - 100.0,
            "wheel scrolling must shift bot items upward (before={}, after={})",
            f32::from(first_before.origin.y),
            f32::from(first_after_wheel.origin.y)
        );

        // 2. Clicking near the bottom of the right-edge overlay scrollbar track jumps further down.
        let track_bottom = point(
            scroll_bounds.right() - px(6.0),
            scroll_bounds.bottom() - px(16.0),
        );
        harness
            .visual_cx
            .simulate_mouse_down(track_bottom, MouseButton::Left, Modifiers::none());
        harness
            .visual_cx
            .simulate_mouse_up(track_bottom, MouseButton::Left, Modifiers::none());
        harness.visual_cx.run_until_parked();

        let first_after_track = harness
            .visual_cx
            .debug_bounds("bot-item-header-item-1")
            .expect("first bot item bounds after scrollbar track click");

        assert!(
            f32::from(first_after_track.origin.y) < f32::from(first_after_wheel.origin.y) - 100.0,
            "clicking bottom of overlay scrollbar track must scroll further down (wheel={}, track={})",
            f32::from(first_after_wheel.origin.y),
            f32::from(first_after_track.origin.y)
        );

        // 3. Switching to another sub-tab and back preserves Items' own independent scroll state.
        harness.panel.update(harness.visual_cx, |panel, cx| {
            panel.select_tab(BotPanelSubTab::Automations, cx);
        });
        harness.visual_cx.run_until_parked();

        assert!(
            harness
                .visual_cx
                .debug_bounds("bot-panel-body-scroll")
                .is_some(),
            "Automations sub-tab must also mount the fill ScrollArea"
        );

        harness.panel.update(harness.visual_cx, |panel, cx| {
            panel.select_tab(BotPanelSubTab::Items, cx);
        });
        harness.visual_cx.run_until_parked();
        let first_after_return = harness
            .visual_cx
            .debug_bounds("bot-item-header-item-1")
            .expect("first bot item bounds after returning to Items tab");

        assert!(
            (f32::from(first_after_return.origin.y) - f32::from(first_after_track.origin.y)).abs()
                <= 1.0,
            "returning to Items tab must preserve its scrolled offset (expected {}, got {})",
            f32::from(first_after_track.origin.y),
            f32::from(first_after_return.origin.y)
        );
    }
}
