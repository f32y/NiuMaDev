//! Auxiliary right-sidebar Bot management panel hosting lazy `Items`,
//! `Automations`, and `Soul & Memory` sub-tabs for a single persistent Bot.

pub(crate) mod automation_dialog;
pub(crate) mod model_options;

mod automations_tab;
mod items_tab;
mod memory_tab;

use std::array;
use std::collections::HashSet;
use std::fmt::Display;
use std::future::Future;

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, AsyncApp, Context, Div, Entity, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle, SharedString, Styled,
    Subscription, WeakEntity, Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{BotAutomationId, BotAutomationRunId, BotId, ChatId, DeviceId, ProviderId};
use nmd_i18n::tr;
use nmd_protocol::bot::{
    BotAutomationRecord, BotAutomationRunRecord, BotItemRecord, BotRecord, BotSummary,
};
use nmd_remote_core::protocol::{
    RemoteBotAutomationRunSummary, RemoteBotAutomationSummary, RemoteBotItemSummary,
    RemoteBotSummary, RemoteCommand,
};
use nmd_ui::{
    ActiveTheme, Badge, Button, EmptyState, FormField, Icon, IconButton, IconName, PaneHeaderBar,
    ScrollArea, SegmentOption, SegmentedControl, StyledExt, TextInputView, ToastTone, UiSize,
    UiTone, center_box, h_stack, text_el, tooltip_text, v_flex, v_stack,
};

use self::automations_tab::BotAutomationsTab;
use self::items_tab::BotItemsTab;
use self::memory_tab::BotMemoryTab;
use crate::app_state::{ActiveSurface, AppState, RemotePeersStore};
use crate::views::ShellOverlayState;
use crate::views::app_actions::{AppActions, open_bot_home_dir};
use crate::views::shell_overlays::OverlayToastExt;
use crate::views::view_helpers::{observe_active_theme_locale, spawn_remote_command_with_toast};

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

pub(super) fn bump_remote_bot_detail_if_ok<T, E>(
    store: &Entity<AppState>,
    res: Result<T, E>,
    cx: &mut App,
) -> bool {
    if res.is_ok() {
        let rp = store.read(cx).remote_peers_store().clone();
        rp.update(cx, |rp, cx| rp.bump_remote_bot_detail_revision(cx));
        true
    } else {
        false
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

/// Returns enabled providers for either the local host or a paired remote peer, falling back to
/// all configured providers when none are marked enabled.
pub(crate) fn selectable_bot_providers_for_target(
    store: &AppState,
    host_id: Option<&DeviceId>,
    cx: &App,
) -> Vec<(ProviderId, String)> {
    let Some(host_id) = host_id else {
        return selectable_bot_providers(store);
    };

    let rp = store.remote_peers_store().read(cx);

    let Some(peer) = rp.peer(host_id) else {
        return Vec::new();
    };

    let mut list: Vec<(ProviderId, String)> = peer
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| (p.id.clone(), p.name.clone()))
        .collect();

    if list.is_empty() {
        list = peer
            .providers
            .iter()
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
    }

    list
}

pub(super) fn open_bot_chat_keeping_panel(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    host_id: Option<DeviceId>,
    chat_id: ChatId,
    chat_name: String,
    bot_id: BotId,
    cx: &mut App,
) {
    if let Some(host_id) = host_id {
        let remote_peers = store.read(cx).remote_peers_store().clone();
        remote_peers.update(cx, |rp, cx| {
            rp.select_remote_bot_chat(host_id, bot_id, chat_id, Some(chat_name), true, cx);
        });
        store.update(cx, |store, cx| {
            store.set_surface(ActiveSurface::Workspace, cx);
        });

        return;
    }

    if store.read(cx).has_open_chat(&chat_id) {
        store.update(cx, |store, cx| {
            store.select_chat(&chat_id, cx);
            store.open_bot_panel_tab(&chat_id, bot_id, cx);
        });
        return;
    }

    let reopen_task = store.update(cx, |store, cx| store.reopen_chat_from_history(&chat_id, cx));
    let store_weak = store.downgrade();
    let overlays_weak = overlays.downgrade();

    cx.spawn(async move |cx| match reopen_task.await {
        Ok(summary) => {
            let _ = store_weak.update(cx, |store, cx| {
                store.open_bot_panel_tab(&summary.chat_id, bot_id, cx);
            });
        }
        Err(err) => {
            let title = cx.update(|cx| tr!(cx, "resume.restore_failed"));
            overlays_weak.toast_err_async(title, Some(SharedString::from(err.to_string())), cx);
        }
    })
    .detach();
}

pub(super) fn resolve_bot_chat_display_name(
    host_id: Option<&DeviceId>,
    chat_id: &ChatId,
    bot_id: &BotId,
    fallback_name: Option<&str>,
    store: &AppState,
    cx: &App,
) -> String {
    if let Some(host_id) = host_id {
        let is_home = store
            .remote_peers_store()
            .read(cx)
            .remote_bot(host_id, bot_id)
            .and_then(|summary| summary.home_chat_id.as_ref())
            == Some(chat_id);

        if is_home {
            return tr!(cx, "bot.home_chat_label").to_string();
        }

        if let Some(fallback) = fallback_name.map(str::trim).filter(|s| !s.is_empty()) {
            return fallback.to_string();
        }

        return tr!(cx, "bot.home_chat_label").to_string();
    }

    let is_home = store
        .bot_summary(bot_id)
        .and_then(|summary| summary.bot.home_chat_id.as_ref())
        == Some(chat_id);

    if is_home {
        return tr!(cx, "bot.home_chat_label").to_string();
    }

    if let Some(title) = store
        .chats()
        .iter()
        .find(|chat| &chat.chat_id == chat_id)
        .map(|chat| chat.title.trim())
        .filter(|title| !title.is_empty())
    {
        return title.to_string();
    }

    if let Some(fallback) = fallback_name.map(str::trim).filter(|s| !s.is_empty()) {
        return fallback.to_string();
    }

    tr!(cx, "bot.home_chat_label").to_string()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bot_open_chat_button(
    id: SharedString,
    chat_name: impl Into<String>,
    host_id: Option<DeviceId>,
    chat_id: ChatId,
    bot_id: BotId,
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    cx: &App,
) -> Button {
    let name = chat_name.into();
    let label = tr!(cx, "bot.open_named_chat", name = name.clone());

    Button::new(id, label)
        .size(UiSize::Xs)
        .ghost()
        .icon(IconName::ExternalLink)
        .on_click(move |_ev, _window, cx| {
            open_bot_chat_keeping_panel(
                &store,
                &overlays,
                host_id.clone(),
                chat_id.clone(),
                name.clone(),
                bot_id.clone(),
                cx,
            );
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
    host_id: Option<DeviceId>,
    bot_id: BotId,
    store: Entity<AppState>,
    remote_peers: Entity<RemotePeersStore>,
    overlays: Entity<ShellOverlayState>,
    window_handle: AnyWindowHandle,
    active: bool,
    active_tab: BotPanelSubTab,
    summary: Option<BotSummary>,
    remote_host_name: Option<String>,
    remote_peer_online: bool,
    remote_summary_snapshot: Option<RemoteBotSummary>,
    remote_items: Vec<BotItemRecord>,
    remote_automations: Vec<BotAutomationRecord>,
    remote_runs: Vec<BotAutomationRunRecord>,
    remote_omitted_automations: HashSet<BotAutomationId>,
    remote_omitted_runs: HashSet<BotAutomationRunId>,
    remote_detail_loaded: bool,
    remote_detail_loading: bool,
    remote_detail_dirty: bool,
    viewing_non_home_chat: bool,
    last_bots_revision: u64,
    last_data_revision: u64,
    last_remote_peers_revision: u64,
    last_remote_detail_revision: u64,
    last_remote_detail_epoch: u64,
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
        Self::new_with_target(None, bot_id, store, overlays, window_handle, cx)
    }

    pub(crate) fn new_remote(
        host_id: DeviceId,
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window_handle: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_target(Some(host_id), bot_id, store, overlays, window_handle, cx)
    }

    fn new_with_target(
        host_id: Option<DeviceId>,
        bot_id: BotId,
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window_handle: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let remote_peers = store.read(cx).remote_peers_store().clone();

        let (
            summary,
            remote_host_name,
            remote_peer_online,
            remote_summary_snapshot,
            viewing_non_home_chat,
            last_bots_revision,
            last_data_revision,
            last_remote_peers_revision,
            last_remote_detail_revision,
            last_remote_detail_epoch,
        ) = {
            let s = store.read(cx);
            let rp = remote_peers.read(cx);

            if let Some(ref hid) = host_id {
                let peer = rp.peer(hid);
                let remote_summary = peer
                    .and_then(|p| p.bots.iter().find(|b| b.bot_id == bot_id))
                    .cloned();
                let summary = remote_summary.as_ref().map(remote_summary_to_bot_summary);
                let viewing_non_home =
                    is_viewing_non_home_remote_bot_chat(rp, hid, summary.as_ref());

                (
                    summary,
                    peer.map(|p| p.host_name.clone()),
                    peer.is_some_and(|p| p.connection_state.is_online()),
                    remote_summary,
                    viewing_non_home,
                    s.bots_revision(),
                    s.data_revision(),
                    rp.revision(),
                    rp.remote_bot_detail_revision(),
                    rp.snapshot().bot_detail_epoch(hid, &bot_id),
                )
            } else {
                let summary = s.bot_summary(&bot_id).cloned();
                let viewing_non_home = is_viewing_non_home_bot_chat(s, summary.as_ref());

                (
                    summary,
                    None,
                    false,
                    None,
                    viewing_non_home,
                    s.bots_revision(),
                    s.data_revision(),
                    rp.revision(),
                    rp.remote_bot_detail_revision(),
                    0,
                )
            }
        };

        let [theme_sub, locale_sub] = observe_active_theme_locale(cx, |this: &Self| this.active);

        let data_sub = if host_id.is_some() {
            cx.observe(&remote_peers, |this, _rp, cx| {
                this.sync_remote_from_store(cx);
            })
        } else {
            cx.observe(&store, |this, _store, cx| {
                if !this.active {
                    return;
                }
                if this.sync_summary_from_store(cx) {
                    cx.notify();
                }
            })
        };

        let subscriptions = vec![data_sub, theme_sub, locale_sub];

        let mut panel = Self {
            host_id: host_id.clone(),
            bot_id,
            store,
            remote_peers,
            overlays,
            window_handle,
            active: true,
            active_tab: BotPanelSubTab::Items,
            summary,
            remote_host_name,
            remote_peer_online,
            remote_summary_snapshot,
            remote_items: Vec::new(),
            remote_automations: Vec::new(),
            remote_runs: Vec::new(),
            remote_omitted_automations: HashSet::new(),
            remote_omitted_runs: HashSet::new(),
            remote_detail_loaded: false,
            remote_detail_loading: false,
            remote_detail_dirty: false,
            viewing_non_home_chat,
            last_bots_revision,
            last_data_revision,
            last_remote_peers_revision,
            last_remote_detail_revision,
            last_remote_detail_epoch,
            items_tab: None,
            automations_tab: None,
            memory_tab: None,
            tab_scroll_handles: array::from_fn(|_| ScrollHandle::new()),
            _subscriptions: subscriptions,
        };

        if panel.summary.is_some() {
            panel.ensure_active_tab(cx);
        }

        if host_id.is_some() && panel.remote_peer_online {
            panel.fetch_remote_detail(cx);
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
            if self.host_id.is_some() {
                self.sync_remote_from_store(cx);

                if self.remote_peer_online
                    && (!self.remote_detail_loaded || self.remote_detail_dirty)
                {
                    self.fetch_remote_detail(cx);
                }
            } else {
                self.sync_summary_from_store(cx);
            }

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

        let host_id = self.host_id.clone();
        let bot_id = self.bot_id.clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let active = self.active && self.active_tab == BotPanelSubTab::Items;
        let initial_remote = self.remote_items.clone();
        let tab = cx.new(|cx| BotItemsTab::new(host_id, bot_id, store, overlays, active, cx));

        if self.host_id.is_some() && !initial_remote.is_empty() {
            tab.update(cx, |t, cx| t.set_remote_items(initial_remote, cx));
        }

        self.items_tab = Some(tab.clone());

        tab
    }

    fn ensure_automations_tab(&mut self, cx: &mut Context<Self>) -> Entity<BotAutomationsTab> {
        if let Some(tab) = &self.automations_tab {
            return tab.clone();
        }

        let host_id = self.host_id.clone();
        let bot_id = self.bot_id.clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let active = self.active && self.active_tab == BotPanelSubTab::Automations;
        let initial_autos = self.remote_automations.clone();
        let initial_runs = self.remote_runs.clone();
        let initial_omitted_autos = self.remote_omitted_automations.clone();
        let initial_omitted_runs = self.remote_omitted_runs.clone();
        let tab = cx.new(|cx| BotAutomationsTab::new(host_id, bot_id, store, overlays, active, cx));

        if self.host_id.is_some() && (!initial_autos.is_empty() || !initial_runs.is_empty()) {
            tab.update(cx, |t, cx| {
                t.set_remote_data(
                    initial_autos,
                    initial_runs,
                    initial_omitted_autos,
                    initial_omitted_runs,
                    cx,
                );
            });
        }

        self.automations_tab = Some(tab.clone());

        tab
    }

    fn ensure_memory_tab(&mut self, cx: &mut Context<Self>) -> Entity<BotMemoryTab> {
        if let Some(tab) = &self.memory_tab {
            return tab.clone();
        }

        let host_id = self.host_id.clone();
        let bot_id = self.bot_id.clone();
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let window_handle = self.window_handle;
        let active = self.active && self.active_tab == BotPanelSubTab::Memory;
        let tab = cx.new(|cx| {
            BotMemoryTab::new(host_id, bot_id, store, overlays, window_handle, active, cx)
        });
        self.memory_tab = Some(tab.clone());

        tab
    }

    fn sync_remote_from_store(&mut self, cx: &mut Context<Self>) {
        let Some(host_id) = self.host_id.clone() else {
            return;
        };

        let (rev, detail_rev, detail_epoch, host_name, online, next_remote_summary, next_non_home) = {
            let rp = self.remote_peers.read(cx);
            let rev = rp.revision();

            if rev == self.last_remote_peers_revision {
                return;
            }

            let peer = rp.peer(&host_id);
            let remote_summary = peer
                .and_then(|p| p.bots.iter().find(|b| b.bot_id == self.bot_id))
                .cloned();
            let converted = remote_summary.as_ref().map(remote_summary_to_bot_summary);
            let non_home = is_viewing_non_home_remote_bot_chat(rp, &host_id, converted.as_ref());

            (
                rev,
                rp.remote_bot_detail_revision(),
                rp.snapshot().bot_detail_epoch(&host_id, &self.bot_id),
                peer.map(|p| p.host_name.clone()),
                peer.is_some_and(|p| p.connection_state.is_online()),
                remote_summary,
                non_home,
            )
        };

        self.last_remote_peers_revision = rev;

        let summary_changed = self.remote_summary_snapshot != next_remote_summary;
        let detail_rev_changed = self.last_remote_detail_revision != detail_rev
            || self.last_remote_detail_epoch != detail_epoch;
        let came_online = !self.remote_peer_online && online;
        let mut ui_changed = false;

        if self.remote_host_name != host_name {
            self.remote_host_name = host_name;
            ui_changed = true;
        }

        self.remote_peer_online = online;
        self.last_remote_detail_revision = detail_rev;
        self.last_remote_detail_epoch = detail_epoch;

        if summary_changed {
            self.remote_summary_snapshot = next_remote_summary.clone();
            self.summary = next_remote_summary
                .as_ref()
                .map(remote_summary_to_bot_summary);

            if self.summary.is_some() {
                self.ensure_active_tab(cx);
            }

            ui_changed = true;
        }

        if self.viewing_non_home_chat != next_non_home {
            self.viewing_non_home_chat = next_non_home;
            ui_changed = true;
        }

        if summary_changed || detail_rev_changed || came_online {
            if self.active && online {
                self.fetch_remote_detail(cx);
            } else {
                self.remote_detail_dirty = true;
            }
        }

        if ui_changed && self.active {
            cx.notify();
        }
    }

    fn fetch_remote_detail(&mut self, cx: &mut Context<Self>) {
        let Some(host_id) = self.host_id.clone() else {
            return;
        };

        if self.remote_detail_loading {
            self.remote_detail_dirty = true;
            return;
        }

        let Some(manager) = self.store.read(cx).runtime().remote_peers() else {
            return;
        };

        self.remote_detail_loading = true;
        self.remote_detail_dirty = false;
        let bot_id = self.bot_id.clone();

        let task = Tokio::spawn(
            cx,
            async move { manager.get_bot_detail(host_id, bot_id).await },
        );

        cx.spawn(async move |this, cx| {
            let res = task.await;

            let _ = this.update(cx, |this, cx| {
                this.remote_detail_loading = false;

                if let Ok(Ok(payload)) = res {
                    let items: Vec<BotItemRecord> =
                        payload.items.iter().map(remote_item_to_record).collect();

                    let automations: Vec<BotAutomationRecord> = payload
                        .automations
                        .iter()
                        .map(remote_automation_to_record)
                        .collect();

                    let omitted_automations: HashSet<BotAutomationId> = payload
                        .automations
                        .iter()
                        .filter(|a| a.detail_omitted)
                        .map(|a| a.automation_id.clone())
                        .collect();

                    let runs: Vec<BotAutomationRunRecord> = payload
                        .recent_runs
                        .iter()
                        .map(remote_run_to_record)
                        .collect();

                    let omitted_runs: HashSet<BotAutomationRunId> = payload
                        .recent_runs
                        .iter()
                        .filter(|r| r.detail_omitted)
                        .map(|r| r.run_id.clone())
                        .collect();

                    this.summary = Some(remote_summary_to_bot_summary(&payload.bot));
                    this.remote_summary_snapshot = Some(payload.bot);
                    this.remote_items = items.clone();
                    this.remote_automations = automations.clone();
                    this.remote_runs = runs.clone();
                    this.remote_omitted_automations = omitted_automations.clone();
                    this.remote_omitted_runs = omitted_runs.clone();
                    this.remote_detail_loaded = true;

                    if let Some(tab) = &this.items_tab {
                        tab.update(cx, |t, cx| t.set_remote_items(items, cx));
                    }

                    if let Some(tab) = &this.automations_tab {
                        tab.update(cx, |t, cx| {
                            t.set_remote_data(
                                automations,
                                runs,
                                omitted_automations,
                                omitted_runs,
                                cx,
                            );
                        });
                    }

                    this.ensure_active_tab(cx);
                    cx.notify();
                }

                if this.remote_detail_dirty && this.active && this.remote_peer_online {
                    this.fetch_remote_detail(cx);
                }
            });
        })
        .detach();
    }

    fn sync_summary_from_store(&mut self, cx: &mut Context<Self>) -> bool {
        let (bots_rev, data_rev) = {
            let s = self.store.read(cx);
            (s.bots_revision(), s.data_revision())
        };

        if bots_rev == self.last_bots_revision && data_rev == self.last_data_revision {
            return false;
        }

        let mut changed = false;

        if bots_rev != self.last_bots_revision {
            self.last_bots_revision = bots_rev;
            let next_summary = self.store.read(cx).bot_summary(&self.bot_id).cloned();

            if self.summary != next_summary {
                self.summary = next_summary;
                if self.summary.is_some() {
                    self.ensure_active_tab(cx);
                }
                changed = true;
            }
        }

        self.last_data_revision = data_rev;
        let next_non_home =
            is_viewing_non_home_bot_chat(self.store.read(cx), self.summary.as_ref());

        if self.viewing_non_home_chat != next_non_home {
            self.viewing_non_home_chat = next_non_home;
            changed = true;
        }

        changed
    }

    fn toggle_paused(&mut self, cx: &mut Context<Self>) {
        let Some(summary) = self.summary.as_ref() else {
            return;
        };

        let next_paused = !summary.bot.paused;

        if let Some(host_id) = self.host_id.clone() {
            spawn_remote_command_with_toast(
                &self.store,
                &self.overlays,
                host_id,
                RemoteCommand::BotSetPaused {
                    bot_id: self.bot_id.clone(),
                    paused: next_paused,
                },
                cx,
            );

            return;
        }

        AppActions::new(&self.store, &self.overlays, cx)
            .toggle_bot_paused(self.bot_id.clone(), next_paused);
    }

    fn render_header(&self, summary: &BotSummary, cx: &mut Context<Self>) -> PaneHeaderBar {
        let theme = cx.theme();
        let bot = &summary.bot;
        let host_id_edit = self.host_id.clone();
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
                        .when(self.host_id.is_some(), |el| {
                            let icon = if self.remote_peer_online {
                                IconName::Cloud
                            } else {
                                IconName::CloudOff
                            };

                            el.child(Icon::new(icon).size(px(12.0)).color(theme.fg_muted))
                        })
                        .child(status_badge),
                )
                .when_some(
                    self.remote_host_name
                        .clone()
                        .or_else(|| summary.specialty_preview.clone()),
                    |el, preview| {
                        el.child(
                            text_el(11.0, theme.fg_muted, SharedString::from(preview)).truncate(),
                        )
                    },
                ),
        );

        let home_chat_btn = self
            .viewing_non_home_chat
            .then(|| bot.home_chat_id.clone())
            .flatten()
            .map(|home_chat_id| {
                bot_open_chat_button(
                    SharedString::new_static("bot-panel-open-home-chat"),
                    tr!(cx, "bot.home_chat_label").to_string(),
                    self.host_id.clone(),
                    home_chat_id,
                    bot.id.clone(),
                    self.store.clone(),
                    self.overlays.clone(),
                    cx,
                )
            });

        let trailing = h_stack(4.0)
            .flex_shrink_0()
            .when_some(home_chat_btn, |el, btn| el.child(btn))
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
                            if let Some(host_id) = host_id_edit.clone() {
                                overlays.open_edit_remote_bot(host_id, bot_id_edit.clone(), cx);
                            } else {
                                overlays.open_edit_bot(bot_id_edit.clone(), cx);
                            }
                        });
                    }),
            )
            .when(self.host_id.is_none(), |el| {
                el.child(
                    IconButton::new("bot-panel-open-home", IconName::FolderOpen)
                        .size(UiSize::Xs)
                        .ghost()
                        .tooltip(tooltip_text(tr!(cx, "bot.open_home_folder")))
                        .on_click(move |_ev, _window, cx| {
                            open_bot_home_dir(&store_reveal, &bot_id_reveal, cx);
                        }),
                )
            });

        PaneHeaderBar::new()
            .auto_height()
            .padding(12.0, 10.0)
            .leading(leading)
            .trailing(trailing)
    }
}

fn is_viewing_non_home_bot_chat(store: &AppState, summary: Option<&BotSummary>) -> bool {
    let Some(home_chat_id) = summary.and_then(|s| s.bot.home_chat_id.as_ref()) else {
        return false;
    };

    store
        .active_chat_id()
        .is_some_and(|active_id| active_id != home_chat_id)
}

fn is_viewing_non_home_remote_bot_chat(
    rp: &RemotePeersStore,
    host_id: &DeviceId,
    summary: Option<&BotSummary>,
) -> bool {
    let Some(home_chat_id) = summary.and_then(|s| s.bot.home_chat_id.as_ref()) else {
        return false;
    };

    rp.selected_remote_chat()
        .filter(|(h, _)| h == host_id)
        .is_some_and(|(_, cid)| cid != home_chat_id)
}

fn remote_summary_to_bot_summary(remote: &RemoteBotSummary) -> BotSummary {
    BotSummary {
        bot: BotRecord {
            id: remote.bot_id.clone(),
            name: remote.name.clone(),
            slug: remote.slug.clone(),
            workspace_id: remote.workspace_id.clone(),
            provider_id: remote.provider_id.clone(),
            model_override: remote.model_override.clone(),
            thought_level_override: remote.thought_level_override.clone(),
            permission_mode: remote.permission_mode.clone(),
            avatar_emoji: remote.avatar_emoji.clone(),
            avatar_color: remote.avatar_color.clone(),
            home_chat_id: remote.home_chat_id.clone(),
            first_run: false,
            paused: remote.paused,
            sort_order: 0,
            config: serde_json::Value::Object(Default::default()),
            created_at_ms: remote.updated_at_ms,
            updated_at_ms: remote.updated_at_ms,
        },
        specialty_preview: remote.specialty_preview.clone(),
        needs_you_count: remote.needs_you_count,
        active_run_count: remote.active_run_count,
    }
}

pub(super) fn remote_item_to_record(remote: &RemoteBotItemSummary) -> BotItemRecord {
    BotItemRecord {
        id: remote.item_id.clone(),
        bot_id: remote.bot_id.clone(),
        number: remote.number,
        origin_chat_id: remote.origin_chat_id.clone(),
        title: remote.title.clone(),
        description: remote.description.clone(),
        done_means: remote.done_means.clone(),
        status: remote.status,
        wait_note: remote.wait_note.clone(),
        question: remote.question.clone(),
        links: remote.links.clone(),
        version: remote.version,
        last_activity_at_ms: remote.last_activity_at_ms,
        created_at_ms: remote.created_at_ms,
        updated_at_ms: remote.updated_at_ms,
    }
}

pub(super) fn remote_automation_to_record(
    remote: &RemoteBotAutomationSummary,
) -> BotAutomationRecord {
    BotAutomationRecord {
        id: remote.automation_id.clone(),
        bot_id: remote.bot_id.clone(),
        name: remote.name.clone(),
        prompt: remote.prompt.clone(),
        schedule: remote.schedule.clone(),
        timezone: remote.timezone.clone(),
        target_mode: remote.target_mode.clone(),
        precheck: remote.precheck.clone(),
        pipeline: remote.pipeline.clone(),
        enabled: remote.enabled,
        once: remote.once,
        missed_run_grace_ms: remote.missed_run_grace_ms,
        next_run_at_ms: remote.next_run_at_ms,
        last_run_at_ms: remote.last_run_at_ms,
        created_at_ms: remote.updated_at_ms,
        updated_at_ms: remote.updated_at_ms,
    }
}

pub(super) fn remote_run_to_record(
    remote: &RemoteBotAutomationRunSummary,
) -> BotAutomationRunRecord {
    BotAutomationRunRecord {
        id: remote.run_id.clone(),
        automation_id: remote.automation_id.clone(),
        bot_id: remote.bot_id.clone(),
        trigger_type: remote.trigger_type,
        status: remote.status,
        scheduled_for_ms: remote.scheduled_for_ms,
        started_at_ms: remote.started_at_ms,
        finished_at_ms: remote.finished_at_ms,
        chat_id: remote.chat_id.clone(),
        precheck: remote.precheck.clone(),
        item_runs: remote.item_runs.clone(),
        script_errors: remote.script_errors.clone(),
        summary_text: remote.summary_text.clone(),
        error_text: remote.error_text.clone(),
        created_at_ms: remote.created_at_ms,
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
