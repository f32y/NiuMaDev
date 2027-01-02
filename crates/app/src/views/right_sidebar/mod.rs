//! Per-chat auxiliary right sidebar shell hosting multi-tab `AuxTab` panes.
//!
//! Designed with explicit `parent_chat_id` scoping so future multi-pane layouts can mount an
//! independent `RightSidebarPane` per visible chat pane. Observes `AppState` strictly via
//! `right_panel_revision` and isolates hosted tabs inside `PaneSlot`.

mod side_chat_pane;

use std::collections::HashMap;

use gpui::{
    Anchor, AnimationExt, AnyWindowHandle, App, AppContext, Context, Entity, EventEmitter,
    FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Render,
    SharedString, SpringAnimation, SpringPlayback, StatefulInteractiveElement, Styled,
    Subscription, WeakEntity, Window, WindowControlArea, div, point, px,
};
use nmd_app_core::ToastMessage;
use nmd_base::id::{BotId, ChatId, DeviceId, TranscriptItemId};
use nmd_chat_ui::{ChatView, ChatViewEvent};
use nmd_i18n::tr;
use nmd_platform::capabilities::capabilities;
use nmd_protocol::chat::RewoundPromptDraft;
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{
    ActiveTheme, Badge, Button, ButtonVariant, CollapsiblePaneMotion, ContextMenuItem,
    DotPulseSpinner, EmptyState, Icon, IconButton, IconName, InsetCanvas, PopoverMenu, ScrollArea,
    ScrollableTabStrip, Selectable, StyledExt, TabPill, TabStripState, UiSize, UiTone, h_between,
    h_stack, text_el, tooltip_text, v_flex, v_stack,
};

use self::side_chat_pane::{SideChatPane, SideChatPaneEvent, SideChatPaneInit};
use crate::app_state::{
    AppState, AuxTab, AuxTabType, ChatRightPanelState, RemotePeersStore, SideChatEntry,
};
use crate::views::app_actions::{AppActions, PromptPayload, emit_err_toast};
use crate::views::bot_panel::BotPanelView;
use crate::views::topbar_view::{topbar_left_inset_px, topbar_right_cluster_reserve_px};
use crate::views::view_helpers::observe_theme_locale;
use crate::views::workspace_view::chat_session_host::focus_handle_deferred;
use crate::views::workspace_view::trust_modal_host::PendingTrustApproval;
use crate::views::{INSET_MARGIN, ShellOverlayState};
use crate::window::TITLEBAR_HEIGHT;

const TAB_EDGE_FADE_WIDTH_PX: f32 = 16.0;
const TAB_PILL_MIN_WIDTH_PX: f32 = 76.0;
const TAB_PILL_MAX_WIDTH_PX: f32 = 164.0;

#[derive(Clone, Debug)]
pub(crate) struct ParentChatContext {
    pub chat_id: ChatId,
    pub workspace_name: String,
    pub workspace_root: Option<SharedString>,
}

#[derive(Clone)]
pub(crate) enum RightSidebarEvent {
    ChatViewEvent(Box<ChatViewEvent>),
    TrustApprovalNeeded(Box<PendingTrustApproval>),
    DeleteSideChat {
        parent_chat_id: ChatId,
        side_chat_id: ChatId,
    },
    RequestDeleteSideChat {
        parent_chat_id: ChatId,
        side_chat_id: ChatId,
        title: String,
    },
}

struct HostedSideChat {
    parent_chat_id: ChatId,
    pane: Entity<SideChatPane>,
    _sub: Subscription,
}

pub(crate) struct RightSidebarPane {
    store: Entity<AppState>,
    remote_peers: Entity<RemotePeersStore>,
    overlays: Entity<ShellOverlayState>,
    parent_chat: Option<ParentChatContext>,
    panel_state: ChatRightPanelState,
    last_right_panel_revision: u64,
    last_bots_revision: u64,
    last_remote_peers_revision: u64,
    sidebar_open: bool,
    sidebar_width_px: u32,
    last_sidebar_width_revision: u64,
    animate_left_inset: bool,
    tab_strip: TabStripState,
    side_panes: HashMap<ChatId, HostedSideChat>,
    bot_panes: HashMap<BotId, Entity<BotPanelView>>,
    bot_tab_badges: Vec<(BotId, String, u32, bool)>,
    remote_bot: Option<(DeviceId, BotId)>,
    remote_panel_open: bool,
    remote_panel_maximized: bool,
    remote_bot_tab_meta: Option<(String, u32, bool)>,
    remote_bot_panes: HashMap<(DeviceId, BotId), Entity<BotPanelView>>,
    pending_prompts: HashMap<ChatId, String>,
    pending_quotes: HashMap<ChatId, Vec<String>>,
    window_handle: AnyWindowHandle,
    window_visible: bool,
    is_fullscreen: bool,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RightSidebarEvent> for RightSidebarPane {}

impl RightSidebarPane {
    pub(crate) fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            last_right_panel_revision,
            last_bots_revision,
            sidebar_open,
            sidebar_width_px,
            last_sidebar_width_revision,
            window_runtime,
            remote_peers,
        ) = {
            let s = store.read(cx);

            (
                s.right_panel_revision(),
                s.bots_revision(),
                s.sidebar_open(),
                s.sidebar_width().round() as u32,
                s.sidebar_width_revision(),
                s.window_runtime().clone(),
                s.remote_peers_store().clone(),
            )
        };

        let last_remote_peers_revision = remote_peers.read(cx).revision();
        let window_visible = window_runtime.read(cx).window_visible();

        let store_sub = cx.observe(&store, |this, _store, cx| {
            this.sync_from_store_if_needed(cx);
        });

        let remote_peers_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rev = rp.read(cx).revision();

            if rev == this.last_remote_peers_revision {
                return;
            }

            this.last_remote_peers_revision = rev;
            this.sync_remote_bot_meta(cx);
        });

        let window_runtime_sub = cx.observe(&window_runtime, |this, rt, cx| {
            let visible = rt.read(cx).window_visible();

            if this.window_visible == visible {
                return;
            }

            this.window_visible = visible;
            this.sync_bot_panes_active(cx);
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);

        let mut subscriptions = vec![
            store_sub,
            remote_peers_sub,
            window_runtime_sub,
            theme_sub,
            locale_sub,
        ];

        let is_fullscreen = window.is_fullscreen();

        if capabilities().uses_custom_titlebar_chrome {
            let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
                let next_fullscreen = window.is_fullscreen();

                if this.is_fullscreen != next_fullscreen {
                    this.is_fullscreen = next_fullscreen;

                    let affects_layout = if capabilities().has_windows_caption_controls {
                        this.panel_state.open
                    } else {
                        this.panel_state.open && this.panel_state.maximized
                    };

                    if affects_layout {
                        cx.notify();
                    }
                }
            });
            subscriptions.push(bounds_sub);
        }

        Self {
            store,
            remote_peers,
            overlays,
            parent_chat: None,
            panel_state: ChatRightPanelState::default(),
            last_right_panel_revision,
            last_bots_revision,
            last_remote_peers_revision,
            sidebar_open,
            sidebar_width_px,
            last_sidebar_width_revision,
            animate_left_inset: false,
            tab_strip: TabStripState::new(),
            side_panes: HashMap::new(),
            bot_panes: HashMap::new(),
            bot_tab_badges: Vec::new(),
            remote_bot: None,
            remote_panel_open: false,
            remote_panel_maximized: false,
            remote_bot_tab_meta: None,
            remote_bot_panes: HashMap::new(),
            pending_prompts: HashMap::new(),
            pending_quotes: HashMap::new(),
            window_handle: window.window_handle(),
            window_visible,
            is_fullscreen,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn set_parent_chat(
        &mut self,
        parent: Option<ParentChatContext>,
        cx: &mut Context<Self>,
    ) {
        let same_parent = match (&self.parent_chat, &parent) {
            (Some(prev), Some(next)) => {
                prev.chat_id == next.chat_id
                    && prev.workspace_name == next.workspace_name
                    && prev.workspace_root == next.workspace_root
            }
            (None, None) => true,
            _ => false,
        };

        if same_parent {
            return;
        }

        self.parent_chat = parent;

        let next_state = self
            .parent_chat
            .as_ref()
            .map(|ctx| self.store.read(cx).right_panel_state(&ctx.chat_id))
            .unwrap_or_default();

        self.last_right_panel_revision = self.store.read(cx).right_panel_revision();

        if next_state.maximized {
            let s = self.store.read(cx);
            self.sidebar_open = s.sidebar_open();
            self.sidebar_width_px = s.sidebar_width().round() as u32;
            self.last_sidebar_width_revision = s.sidebar_width_revision();
        }

        self.animate_left_inset = false;
        self.reset_tabs_scroll_state();

        if self.panel_state != next_state {
            self.panel_state = next_state;
            self.reconcile_hosted_panes(cx);
            self.scroll_active_tab_into_view();
            cx.notify();
        } else {
            self.scroll_active_tab_into_view();
        }
    }

    pub(crate) fn set_remote_bot(
        &mut self,
        remote_bot: Option<(DeviceId, BotId)>,
        open: bool,
        maximized: bool,
        cx: &mut Context<Self>,
    ) {
        let effective_open = open && remote_bot.is_some();
        let effective_max = maximized && effective_open;

        if self.remote_bot == remote_bot
            && self.remote_panel_open == effective_open
            && self.remote_panel_maximized == effective_max
        {
            return;
        }

        let max_changed = self.remote_panel_maximized != effective_max;
        self.remote_bot = remote_bot;
        self.remote_panel_open = effective_open;
        self.remote_panel_maximized = effective_max;

        if effective_max {
            let s = self.store.read(cx);
            self.sidebar_open = s.sidebar_open();
            self.sidebar_width_px = s.sidebar_width().round() as u32;
            self.last_sidebar_width_revision = s.sidebar_width_revision();
        }

        self.animate_left_inset = max_changed && effective_open;

        if let Some((host_id, bot_id)) = self.remote_bot.clone() {
            self.ensure_remote_bot_pane_mounted(&host_id, &bot_id, cx);
        }

        self.prune_remote_bot_panes(cx);
        self.remote_bot_tab_meta = self.capture_remote_bot_tab_meta(cx);
        self.sync_bot_panes_active(cx);
        cx.notify();
    }

    fn capture_remote_bot_tab_meta(&self, cx: &Context<Self>) -> Option<(String, u32, bool)> {
        let (host_id, bot_id) = self.remote_bot.as_ref()?;
        let rp = self.remote_peers.read(cx);
        let summary = rp.remote_bot(host_id, bot_id)?;

        Some((
            summary.name.clone(),
            summary.needs_you_count,
            summary.active_run_count > 0,
        ))
    }

    fn prune_remote_bot_panes(&mut self, cx: &Context<Self>) {
        let rp = self.remote_peers.read(cx);

        self.remote_bot_panes
            .retain(|(host_id, bot_id), _| rp.remote_bot(host_id, bot_id).is_some());
    }

    fn sync_remote_bot_meta(&mut self, cx: &mut Context<Self>) {
        self.prune_remote_bot_panes(cx);

        if self.remote_bot.is_none() {
            return;
        }

        let next_meta = self.capture_remote_bot_tab_meta(cx);

        if self.remote_bot_tab_meta != next_meta {
            self.remote_bot_tab_meta = next_meta;
            cx.notify();
        }
    }

    fn ensure_remote_bot_pane_mounted(
        &mut self,
        host_id: &DeviceId,
        bot_id: &BotId,
        cx: &mut Context<Self>,
    ) -> Entity<BotPanelView> {
        let key = (host_id.clone(), bot_id.clone());

        if let Some(pane) = self.remote_bot_panes.get(&key) {
            return pane.clone();
        }

        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let window_handle = self.window_handle;
        let hid = host_id.clone();
        let bid = bot_id.clone();

        let pane =
            cx.new(|cx| BotPanelView::new_remote(hid, bid, store, overlays, window_handle, cx));
        self.remote_bot_panes.insert(key, pane.clone());

        pane
    }

    pub(crate) fn flush_pending_drafts(&mut self, cx: &mut App) {
        for hosted in self.side_panes.values() {
            hosted.pane.update(cx, |pane, cx| {
                pane.flush_pending_draft(cx);
            });
        }
    }

    /// Queues an initial prompt for `side_chat_id` (delivered immediately if the pane is mounted,
    /// or right after it mounts on the next render).
    pub(crate) fn queue_prompt_for_side_chat(
        &mut self,
        side_chat_id: ChatId,
        prompt: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if prompt.trim().is_empty() {
            if let Some(hosted) = self.side_panes.get(&side_chat_id) {
                let handle = hosted.pane.read(cx).input_focus_handle(cx);
                window.focus(&handle, cx);
            }
            return;
        }

        if let Some(hosted) = self.side_panes.get(&side_chat_id) {
            let pane = hosted.pane.clone();
            pane.update(cx, |pane, cx| {
                pane.submit_prompt(prompt, None, cx);
                pane.focus_input(window, cx);
            });
        } else {
            self.pending_prompts.insert(side_chat_id, prompt);
            cx.notify();
        }
    }

    pub(crate) fn focus_active_side_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_from_store_if_needed(cx);

        if let Some(active_id) = self.panel_state.active_side_chat_id()
            && let Some(hosted) = self.side_panes.get(active_id)
        {
            let handle = hosted.pane.read(cx).input_focus_handle(cx);
            window.focus(&handle, cx);
            return true;
        }

        false
    }

    pub(crate) fn open_active_side_find(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_from_store_if_needed(cx);

        let Some(active_id) = self.panel_state.active_side_chat_id().cloned() else {
            return false;
        };
        let Some(hosted) = self.side_panes.get(&active_id) else {
            return false;
        };

        let pane = hosted.pane.clone();
        pane.update(cx, |pane, cx| {
            pane.open_find(window, cx);
        });

        true
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.panel_state
            .active_side_chat_id()
            .and_then(|id| self.side_panes.get(id))
            .is_some_and(|hosted| hosted.pane.read(cx).contains_focused(window, cx))
    }

    /// Quotes `quote` (if non-empty) into `side_chat_id`'s draft input and focuses it,
    /// deferring delivery until mount if the pane has not been created yet.
    /// Returns `true` when a non-empty quote was inserted (or queued for insertion).
    pub(crate) fn queue_quote_or_focus_for_side_chat(
        &mut self,
        side_chat_id: ChatId,
        quote: Option<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_from_store_if_needed(cx);
        let normalized_quote = quote.filter(|text| !text.trim().is_empty());

        if let Some(hosted) = self.side_panes.get(&side_chat_id) {
            let pane = hosted.pane.clone();

            match (normalized_quote, window) {
                (Some(text), Some(window)) => {
                    pane.update(cx, |pane, cx| pane.insert_quote(&text, Some(window), cx))
                }
                (Some(text), None) => {
                    let inserted = pane.update(cx, |pane, cx| pane.insert_quote(&text, None, cx));

                    if inserted {
                        focus_handle_deferred(
                            self.window_handle,
                            pane.read(cx).input_focus_handle(cx),
                            true,
                            cx,
                        );
                    }

                    inserted
                }
                (None, Some(window)) => {
                    let handle = pane.read(cx).input_focus_handle(cx);
                    window.focus(&handle, cx);
                    false
                }
                (None, None) => {
                    focus_handle_deferred(
                        self.window_handle,
                        pane.read(cx).input_focus_handle(cx),
                        false,
                        cx,
                    );

                    false
                }
            }
        } else {
            let queued = if let Some(text) = normalized_quote {
                self.pending_quotes
                    .entry(side_chat_id)
                    .or_default()
                    .push(text);
                true
            } else {
                false
            };

            cx.notify();

            queued
        }
    }

    fn reset_tabs_scroll_state(&mut self) {
        self.tab_strip.reset();
    }

    fn scroll_active_tab_into_view(&mut self) {
        if let Some(active_id) = self.panel_state.active_tab.as_ref()
            && let Some(idx) = self
                .panel_state
                .open_tabs
                .iter()
                .position(|tab| &tab.id == active_id)
        {
            self.tab_strip.scroll_to_item(idx);
        } else if self.panel_state.open_tabs.is_empty() {
            self.reset_tabs_scroll_state();
        }
    }

    /// Scrolls the active tab into view only when the tab strip overflows and the active pill
    /// is currently clipped at either edge, avoiding redundant redraws on repeated clicks.
    fn scroll_active_tab_into_view_if_clipped(&self) -> bool {
        let Some(active_id) = self.panel_state.active_tab.as_ref() else {
            return false;
        };
        let Some(idx) = self
            .panel_state
            .open_tabs
            .iter()
            .position(|tab| &tab.id == active_id)
        else {
            return false;
        };

        self.tab_strip.scroll_item_into_view_if_clipped(idx)
    }

    fn sync_from_store_if_needed(&mut self, cx: &mut Context<Self>) {
        let (rev, bots_rev) = {
            let s = self.store.read(cx);
            (s.right_panel_revision(), s.bots_revision())
        };

        let was_maximized = self.panel_state.maximized;
        let mut changed = false;

        if bots_rev != self.last_bots_revision {
            self.last_bots_revision = bots_rev;

            if self.panel_state.open {
                let next_badges = self.capture_bot_tab_badges(cx);
                if self.bot_tab_badges != next_badges {
                    self.bot_tab_badges = next_badges;
                    changed = true;
                }
            }
        }

        if rev != self.last_right_panel_revision {
            self.last_right_panel_revision = rev;

            let next_state = self
                .parent_chat
                .as_ref()
                .map(|parent| self.store.read(cx).right_panel_state(&parent.chat_id))
                .unwrap_or_default();

            if self.panel_state != next_state {
                let should_scroll_active = self.panel_state.active_tab != next_state.active_tab
                    || self.panel_state.open_tabs.len() != next_state.open_tabs.len();
                self.panel_state = next_state;
                self.reconcile_hosted_panes(cx);

                if should_scroll_active {
                    self.scroll_active_tab_into_view();
                }

                changed = true;
            }
        }

        if self.panel_state.maximized {
            let (sidebar_open, sidebar_width_px, sidebar_width_rev) = {
                let s = self.store.read(cx);
                (
                    s.sidebar_open(),
                    s.sidebar_width().round() as u32,
                    s.sidebar_width_revision(),
                )
            };

            if !was_maximized {
                self.sidebar_open = sidebar_open;
                self.sidebar_width_px = sidebar_width_px;
                self.last_sidebar_width_revision = sidebar_width_rev;
                self.animate_left_inset = false;
            } else {
                if self.sidebar_open != sidebar_open {
                    self.sidebar_open = sidebar_open;
                    self.animate_left_inset = true;
                    changed = true;
                }

                if sidebar_width_rev != self.last_sidebar_width_revision {
                    self.last_sidebar_width_revision = sidebar_width_rev;

                    if self.sidebar_width_px != sidebar_width_px {
                        self.sidebar_width_px = sidebar_width_px;
                        self.animate_left_inset = false;
                        changed = true;
                    }
                }
            }
        } else if was_maximized {
            self.animate_left_inset = false;
        }

        if changed {
            cx.notify();
        }
    }

    /// Handles `Escape` when focus is currently inside the active side chat pane.
    pub(crate) fn handle_escape_if_focused(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(active_id) = self.panel_state.active_side_chat_id().cloned() else {
            return false;
        };
        let Some(hosted) = self.side_panes.get(&active_id) else {
            return false;
        };
        if !hosted.pane.read(cx).contains_focused(window, cx) {
            return false;
        }

        hosted.pane.update(cx, |pane, cx| pane.handle_escape(cx))
    }

    #[cfg(test)]
    pub(crate) fn active_side_chat_pane(&self) -> Option<Entity<SideChatPane>> {
        let active_id = self.panel_state.active_side_chat_id()?;
        self.side_panes
            .get(active_id)
            .map(|hosted| hosted.pane.clone())
    }

    pub(crate) fn active_side_chat_id(&self) -> Option<&ChatId> {
        self.panel_state.active_side_chat_id()
    }

    pub(crate) fn active_side_chat_working(&self, cx: &App) -> bool {
        let Some(active_id) = self.panel_state.active_side_chat_id() else {
            return false;
        };
        self.side_panes
            .get(active_id)
            .is_some_and(|hosted| hosted.pane.read(cx).is_working())
    }

    pub(crate) fn active_side_chat_can_cancel(&self, cx: &App) -> bool {
        let Some(active_id) = self.panel_state.active_side_chat_id() else {
            return false;
        };
        self.side_panes
            .get(active_id)
            .is_some_and(|hosted| hosted.pane.read(cx).can_cancel())
    }

    pub(crate) fn side_chat_view(
        &self,
        side_chat_id: &ChatId,
        cx: &App,
    ) -> Option<Entity<ChatView>> {
        self.side_panes
            .get(side_chat_id)
            .map(|hosted| hosted.pane.read(cx).chat_view().clone())
    }

    pub(crate) fn is_side_chat_of_parent(
        &self,
        side_chat_id: &ChatId,
        parent_chat_id: &ChatId,
    ) -> bool {
        self.side_panes
            .get(side_chat_id)
            .is_some_and(|hosted| &hosted.parent_chat_id == parent_chat_id)
    }

    pub(crate) fn has_live_side_chat(&self, side_chat_id: &ChatId) -> bool {
        self.side_panes.contains_key(side_chat_id)
    }

    pub(crate) fn stop_side_chat(&self, side_chat_id: &ChatId, cx: &mut Context<Self>) -> bool {
        let Some(hosted) = self.side_panes.get(side_chat_id) else {
            return false;
        };
        hosted.pane.update(cx, |pane, cx| pane.stop_generation(cx));
        true
    }

    pub(crate) fn load_rewound_draft(
        &mut self,
        side_chat_id: &ChatId,
        draft: &RewoundPromptDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(hosted) = self.side_panes.get(side_chat_id) else {
            return false;
        };

        hosted
            .pane
            .update(cx, |pane, cx| pane.load_rewound_draft(draft, window, cx));

        true
    }

    pub(crate) fn complete_trust_prompt(
        &mut self,
        side_chat_id: &ChatId,
        provider: ProviderConfig,
        primary: PromptPayload,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        followups: Vec<PromptPayload>,
        cx: &mut Context<Self>,
    ) {
        if let Some(hosted) = self.side_panes.get(side_chat_id) {
            hosted.pane.update(cx, |pane, cx| {
                pane.complete_trust_prompt(provider, primary, optimistic_entry, followups, cx);
            });
        }
    }

    pub(crate) fn cancel_trust_prompt(
        &mut self,
        side_chat_id: &ChatId,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        cx: &mut Context<Self>,
    ) {
        if let Some(hosted) = self.side_panes.get(side_chat_id) {
            hosted.pane.update(cx, |pane, cx| {
                pane.cancel_trust_prompt(optimistic_entry, cx)
            });
        }
    }

    pub(crate) fn cleanup_deleted_side_chat(
        &mut self,
        side_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        if let Some(hosted) = self.side_panes.remove(side_chat_id) {
            hosted.pane.update(cx, |pane, _| {
                pane.discard_pending_draft_save();
            });
        }

        self.pending_prompts.remove(side_chat_id);
        self.pending_quotes.remove(side_chat_id);
    }

    fn create_new_side_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(parent_id) = self.parent_chat.as_ref().map(|p| p.chat_id.clone()) else {
            return;
        };

        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let this_weak = cx.weak_entity();
        let window_handle = window.window_handle();

        AppActions::new(&store, &overlays, cx).spawn_create_side_chat(
            parent_id,
            window_handle,
            move |entry, window, cx| {
                let _ = this_weak.update(cx, |this, cx| {
                    this.ensure_pane_mounted(&entry, cx);
                    this.focus_active_side_input(window, cx);
                });
            },
            |_| {},
        );
    }

    fn handle_side_pane_event(&mut self, event: &SideChatPaneEvent, cx: &mut Context<Self>) {
        match event {
            SideChatPaneEvent::ChatViewEvent(chat_event) => {
                cx.emit(RightSidebarEvent::ChatViewEvent(chat_event.clone()));
            }
            SideChatPaneEvent::PromoteRequested { side_chat_id } => {
                self.promote_side_chat(side_chat_id.clone(), cx);
            }
            SideChatPaneEvent::DeleteRequested { side_chat_id } => {
                self.delete_side_chat_immediately(side_chat_id.clone(), cx);
            }
            SideChatPaneEvent::TrustApprovalNeeded(pending) => {
                cx.emit(RightSidebarEvent::TrustApprovalNeeded(pending.clone()));
            }
        }
    }

    fn promote_side_chat(&mut self, side_chat_id: ChatId, cx: &mut Context<Self>) {
        let Some(parent_id) = self.parent_chat.as_ref().map(|p| p.chat_id.clone()) else {
            return;
        };

        if let Some(hosted) = self.side_panes.get(&side_chat_id) {
            hosted.pane.update(cx, |pane, cx| {
                pane.flush_pending_draft(cx);
                pane.set_promoting(true, cx);
            });
        }

        let task = self.store.update(cx, |store, cx| {
            store.promote_side_chat(&parent_id, &side_chat_id, cx)
        });

        cx.spawn(async move |this, cx| match task.await {
            Ok(_) => {
                let _ = this.update(cx, |this, _cx| {
                    this.side_panes.remove(&side_chat_id);
                    this.pending_prompts.remove(&side_chat_id);
                    this.pending_quotes.remove(&side_chat_id);
                });
            }
            Err(err) => {
                let _ = this.update(cx, |this, cx| {
                    if let Some(hosted) = this.side_panes.get(&side_chat_id) {
                        hosted.pane.update(cx, |pane, cx| {
                            pane.set_promoting(false, cx);
                        });
                    }

                    emit_err_toast(&this.overlays, ToastMessage::SideChatPromoteFailed, err, cx);
                });
            }
        })
        .detach();
    }

    fn delete_side_chat_immediately(&mut self, side_chat_id: ChatId, cx: &mut Context<Self>) {
        let Some(parent_chat_id) = self.parent_chat.as_ref().map(|p| p.chat_id.clone()) else {
            return;
        };

        cx.emit(RightSidebarEvent::DeleteSideChat {
            parent_chat_id,
            side_chat_id,
        });
    }

    fn reconcile_hosted_panes(&mut self, cx: &mut Context<Self>) {
        let Some(parent) = &self.parent_chat else {
            return;
        };

        let parent_id = &parent.chat_id;

        // Retain panes belonging to other parent chats so background side chats stay live
        // across main-chat switches; for the active parent, drop only deleted/promoted panes.
        self.side_panes.retain(|chat_id, hosted| {
            if &hosted.parent_chat_id != parent_id {
                return true;
            }
            if let Some(entry) = self.panel_state.side_chat(chat_id) {
                hosted.pane.update(cx, |pane, cx| {
                    pane.sync_entry(entry, cx);
                });
                return true;
            }

            false
        });

        // Pre-mount the active side chat or bot panel outside of `Render::render` so creating
        // GPUI child entities never triggers a full-window refresh mid-frame.
        if let Some(active_entry) = self
            .panel_state
            .active_side_chat_id()
            .and_then(|id| self.panel_state.side_chat(id).cloned())
        {
            self.ensure_pane_mounted(&active_entry, cx);
        }

        if let Some(active_bot_id) = self.panel_state.active_bot_panel_id().cloned() {
            self.ensure_bot_pane_mounted(&active_bot_id, cx);
        }

        let live_bot_ids = self.store.read(cx).bot_catalog().clone();

        self.bot_panes.retain(|bot_id, _| {
            live_bot_ids
                .bots
                .iter()
                .any(|summary| &summary.bot.id == bot_id)
        });

        self.bot_tab_badges = self.capture_bot_tab_badges(cx);
        self.sync_bot_panes_active(cx);
    }

    fn capture_bot_tab_badges(&self, cx: &Context<Self>) -> Vec<(BotId, String, u32, bool)> {
        let s = self.store.read(cx);

        self.panel_state
            .open_tabs
            .iter()
            .filter_map(|tab| match &tab.ty {
                AuxTabType::BotPanel { bot_id } => {
                    let summary = s.bot_summary(bot_id);

                    Some((
                        bot_id.clone(),
                        summary.map(|b| b.bot.name.clone()).unwrap_or_default(),
                        summary.map_or(0, |b| b.needs_you_count),
                        summary.is_some_and(|b| b.active_run_count > 0),
                    ))
                }
                AuxTabType::SideChat { .. } => None,
            })
            .collect()
    }

    fn sync_bot_panes_active(&self, cx: &mut Context<Self>) {
        let active_local_bot =
            if self.window_visible && self.remote_bot.is_none() && self.panel_state.open {
                self.panel_state.active_bot_panel_id()
            } else {
                None
            };

        for (bot_id, pane) in &self.bot_panes {
            let is_active = active_local_bot == Some(bot_id);
            pane.update(cx, |pane, cx| {
                pane.set_active(is_active, cx);
            });
        }

        let active_remote_bot = if self.window_visible && self.remote_panel_open {
            self.remote_bot.as_ref()
        } else {
            None
        };

        for (key, pane) in &self.remote_bot_panes {
            let is_active = active_remote_bot == Some(key);
            pane.update(cx, |pane, cx| {
                pane.set_active(is_active, cx);
            });
        }
    }

    fn ensure_bot_pane_mounted(
        &mut self,
        bot_id: &BotId,
        cx: &mut Context<Self>,
    ) -> Entity<BotPanelView> {
        if let Some(pane) = self.bot_panes.get(bot_id) {
            return pane.clone();
        }

        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let window_handle = self.window_handle;
        let id = bot_id.clone();

        let pane = cx.new(|cx| BotPanelView::new(id, store, overlays, window_handle, cx));
        self.bot_panes.insert(bot_id.clone(), pane.clone());

        pane
    }

    fn ensure_pane_mounted(
        &mut self,
        entry: &SideChatEntry,
        cx: &mut Context<Self>,
    ) -> Entity<SideChatPane> {
        if let Some(hosted) = self.side_panes.get(&entry.chat_id) {
            return hosted.pane.clone();
        }
        let Some(parent) = self.parent_chat.clone() else {
            unreachable!("cannot mount side chat pane without parent chat context");
        };

        let store = self.store.clone();
        let overlays = self.overlays.clone();

        let parent_chat_id = parent.chat_id.clone();

        let init = SideChatPaneInit {
            parent_chat_id: parent.chat_id,
            entry: entry.clone(),
            workspace_name: parent.workspace_name,
            workspace_root: parent.workspace_root,
            window_handle: self.window_handle,
        };
        let pane = cx.new(|cx| SideChatPane::new(store, overlays, init, cx));
        let sub = cx.subscribe(&pane, |this, _pane, event, cx| {
            this.handle_side_pane_event(event, cx);
        });

        self.side_panes.insert(
            entry.chat_id.clone(),
            HostedSideChat {
                parent_chat_id,
                pane: pane.clone(),
                _sub: sub,
            },
        );

        if let Some(prompt) = self.pending_prompts.remove(&entry.chat_id) {
            pane.update(cx, |pane, cx| {
                pane.submit_prompt(prompt, None, cx);
            });
        }

        if let Some(quotes) = self.pending_quotes.remove(&entry.chat_id) {
            let mut inserted_any = false;

            for quote in quotes {
                inserted_any |= pane.update(cx, |pane, cx| pane.insert_quote(&quote, None, cx));
            }

            if inserted_any {
                focus_handle_deferred(
                    self.window_handle,
                    pane.read(cx).input_focus_handle(cx),
                    true,
                    cx,
                );
            }
        }

        pane
    }

    fn render_tab_strip(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        if let Some((host_id, bot_id)) = &self.remote_bot {
            return self.render_remote_bot_tab_strip(host_id, bot_id, window, cx);
        }

        let parent_id = self.parent_chat.as_ref().map(|p| p.chat_id.clone());
        let hidden_chats = self.panel_state.hidden_side_chats();
        let hidden_count = hidden_chats.len();
        let weak_edges = cx.weak_entity();

        let mut tabs_viewport =
            ScrollableTabStrip::new("right-sidebar-tabs-scroll", &self.tab_strip, cx.entity_id())
                .scrollbar_id("right-sidebar-tabs-scrollbar")
                .fade_width(px(TAB_EDGE_FADE_WIDTH_PX))
                .fade_selectors(
                    "right-sidebar-tabs-fade-left",
                    "right-sidebar-tabs-fade-right",
                )
                .empty_label(tr!(cx, "side_chat.panel_title"))
                .on_fade_edges_change(move |next_edges, cx| {
                    let _ = weak_edges.update(cx, |this, cx| {
                        if this.tab_strip.set_fade_edges(next_edges) {
                            cx.notify();
                        }
                    });
                });

        for tab in &self.panel_state.open_tabs {
            tabs_viewport = tabs_viewport.child(self.render_tab_pill(tab, parent_id.as_ref(), cx));
        }

        let mut right_actions = h_stack(2.0)
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        right_actions = right_actions.child(
            IconButton::new("right-sidebar-new-tab-icon", IconName::Plus)
                .debug_selector(|| "right-sidebar-new-tab-btn".to_string())
                .size(UiSize::Xs)
                .ghost()
                .tooltip(tooltip_text(tr!(cx, "side_chat.new_tab")))
                .on_click(cx.listener(|this, _ev, window, cx| {
                    this.create_new_side_tab(window, cx);
                })),
        );

        if hidden_count > 0
            && let Some(parent_id_menu) = parent_id.clone()
        {
            let store_menu = self.store.clone();
            let hidden_snapshot: Vec<SideChatEntry> = hidden_chats.into_iter().cloned().collect();
            let history_tip = tr!(cx, "side_chat.hidden_history", count = hidden_count);

            let history_menu = PopoverMenu::new("right-sidebar-hidden-history-menu")
                .attach(Anchor::BottomRight)
                .anchor(Anchor::TopRight)
                .offset(point(px(0.0), px(4.0)))
                .trigger(
                    IconButton::new("right-sidebar-hidden-history-btn", IconName::History)
                        .debug_selector(|| "right-sidebar-hidden-history-trigger".to_string())
                        .size(UiSize::Xs)
                        .ghost()
                        .tooltip(tooltip_text(history_tip)),
                )
                .items(move |_window, cx| {
                    let mut items = Vec::with_capacity(hidden_snapshot.len());

                    for entry in &hidden_snapshot {
                        let label = display_side_chat_title(entry, cx);
                        let store_reopen = store_menu.clone();
                        let parent_reopen = parent_id_menu.clone();
                        let side_reopen = entry.chat_id.clone();

                        items.push(
                            ContextMenuItem::action(label, move |_window, cx| {
                                store_reopen.update(cx, |store, cx| {
                                    store.open_side_chat_tab(&parent_reopen, &side_reopen, cx);
                                });
                            })
                            .with_icon(IconName::GitBranch),
                        );
                    }

                    items
                });
            right_actions = right_actions.child(history_menu);
        }

        if let Some(parent_id_max) = parent_id {
            let is_maximized = self.panel_state.maximized;
            let store_max = self.store.clone();

            let max_icon = if is_maximized {
                IconName::Minimize2
            } else {
                IconName::Maximize2
            };

            let max_tip = if is_maximized {
                tr!(cx, "side_chat.restore_panel")
            } else {
                tr!(cx, "side_chat.maximize_panel")
            };

            right_actions = right_actions.child(
                IconButton::new("right-sidebar-maximize-icon", max_icon)
                    .debug_selector(|| "right-sidebar-maximize-btn".to_string())
                    .size(UiSize::Xs)
                    .ghost()
                    .tooltip(tooltip_text(max_tip))
                    .on_click(move |_ev, _window, cx| {
                        cx.stop_propagation();
                        store_max.update(cx, |store, cx| {
                            store.toggle_right_panel_maximized(&parent_id_max, cx);
                        });
                    }),
            );
        }

        let left_inset_target = if self.panel_state.maximized {
            topbar_left_inset_px(self.sidebar_open, self.sidebar_width_px as f32, window)
        } else {
            px(4.0)
        };

        let left_inset_playback = if self.animate_left_inset {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let left_spacer = div()
            .debug_selector(|| "right-sidebar-left-inset".to_string())
            .h_full()
            .flex_shrink_0()
            .with_spring(
                "right-sidebar-left-inset-spring",
                SpringAnimation::new(CollapsiblePaneMotion::DEFAULT_SPRING)
                    .to(left_inset_target)
                    .with_epsilon(0.5)
                    .playback(left_inset_playback),
                |spacer, current_width: Pixels| spacer.w(current_width.max(px(0.0))),
            );

        let right_reserve = (topbar_right_cluster_reserve_px(true, window) - INSET_MARGIN).max(4.0);

        let mut strip = div()
            .debug_selector(|| "right-sidebar-tab-strip".to_string())
            .flex()
            .items_center()
            .h(px(TITLEBAR_HEIGHT))
            .pr(px(right_reserve))
            .flex_shrink_0()
            .child(left_spacer)
            .child(
                h_between()
                    .flex_min_w_0()
                    .h_full()
                    .gap(px(4.0))
                    .child(tabs_viewport)
                    .child(right_actions),
            );

        if capabilities().uses_custom_titlebar_chrome {
            strip = strip.window_control_area(WindowControlArea::Drag);
        }

        strip
    }

    fn render_remote_bot_tab_strip(
        &self,
        host_id: &DeviceId,
        bot_id: &BotId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = cx.theme();
        let (title, badge_count, is_working) = self
            .remote_bot_tab_meta
            .clone()
            .unwrap_or_else(|| (tr!(cx, "bot.section_title").to_string(), 0, false));
        let tab_dom_id = format!("remote-bot-{}-{}", host_id.as_str(), bot_id.as_str());
        let rp_close = self.remote_peers.clone();
        let rp_mid = self.remote_peers.clone();
        let rp_max = self.remote_peers.clone();

        let leading = if is_working {
            DotPulseSpinner::new(SharedString::from(format!(
                "right-tab-spinner-{tab_dom_id}"
            )))
            .size(px(4.5))
            .color(theme.accent)
            .into_any_element()
        } else {
            Icon::new(IconName::Cloud)
                .size(px(11.5))
                .color(theme.accent)
                .into_any_element()
        };

        let mut pill = TabPill::new(
            format!("right-sidebar-tab-{tab_dom_id}"),
            SharedString::from(title),
        )
        .selected(true)
        .min_width(px(TAB_PILL_MIN_WIDTH_PX))
        .max_width(px(TAB_PILL_MAX_WIDTH_PX))
        .leading(leading)
        .on_middle_click(move |_ev, _window, cx| {
            rp_mid.update(cx, |rp, cx| {
                rp.set_remote_bot_panel_open(false, cx);
            });
        })
        .close_button(
            format!("right-sidebar-tab-close-{tab_dom_id}"),
            tr!(cx, "side_chat.close_tab"),
            move |_ev, _window, cx| {
                rp_close.update(cx, |rp, cx| {
                    rp.set_remote_bot_panel_open(false, cx);
                });
            },
        );

        if badge_count > 0 {
            pill = pill.badge(Badge::new(badge_count.to_string()).tone(UiTone::Warn));
        }

        let max_icon = if self.remote_panel_maximized {
            IconName::Minimize2
        } else {
            IconName::Maximize2
        };

        let max_tip = if self.remote_panel_maximized {
            tr!(cx, "side_chat.restore_panel")
        } else {
            tr!(cx, "side_chat.maximize_panel")
        };

        let right_actions = h_stack(2.0)
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                IconButton::new("right-sidebar-maximize-icon", max_icon)
                    .debug_selector(|| "right-sidebar-maximize-btn".to_string())
                    .size(UiSize::Xs)
                    .ghost()
                    .tooltip(tooltip_text(max_tip))
                    .on_click(move |_ev, _window, cx| {
                        cx.stop_propagation();
                        rp_max.update(cx, |rp, cx| {
                            rp.toggle_remote_bot_panel_maximized(cx);
                        });
                    }),
            );

        let left_inset_target = if self.remote_panel_maximized {
            topbar_left_inset_px(self.sidebar_open, self.sidebar_width_px as f32, window)
        } else {
            px(4.0)
        };

        let left_inset_playback = if self.animate_left_inset {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let left_spacer = div()
            .debug_selector(|| "right-sidebar-left-inset".to_string())
            .h_full()
            .flex_shrink_0()
            .with_spring(
                "right-sidebar-left-inset-spring",
                SpringAnimation::new(CollapsiblePaneMotion::DEFAULT_SPRING)
                    .to(left_inset_target)
                    .with_epsilon(0.5)
                    .playback(left_inset_playback),
                |spacer, current_width: Pixels| spacer.w(current_width.max(px(0.0))),
            );

        let right_reserve = (topbar_right_cluster_reserve_px(true, window) - INSET_MARGIN).max(4.0);

        let mut strip = div()
            .debug_selector(|| "right-sidebar-tab-strip".to_string())
            .flex()
            .items_center()
            .h(px(TITLEBAR_HEIGHT))
            .pr(px(right_reserve))
            .flex_shrink_0()
            .child(left_spacer)
            .child(
                h_between()
                    .flex_min_w_0()
                    .h_full()
                    .gap(px(4.0))
                    .child(h_stack(4.0).flex_min_w_0().child(pill))
                    .child(right_actions),
            );

        if capabilities().uses_custom_titlebar_chrome {
            strip = strip.window_control_area(WindowControlArea::Drag);
        }

        strip
    }

    fn render_tab_pill(
        &self,
        tab: &AuxTab,
        parent_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) -> TabPill {
        let theme = cx.theme();
        let is_active = self.panel_state.active_tab.as_ref() == Some(&tab.id);

        let (title, is_working, tab_icon, badge_count, tab_dom_id) = match &tab.ty {
            AuxTabType::SideChat { side_chat_id } => {
                let entry = self.panel_state.side_chat(side_chat_id);
                let title = entry
                    .map(|e| display_side_chat_title(e, cx))
                    .unwrap_or_else(|| tr!(cx, "side_chat.default_tab_title"));
                let working = entry.is_some_and(|e| e.phase.is_working());

                (
                    title,
                    working,
                    IconName::GitBranch,
                    0u32,
                    side_chat_id.as_str().to_string(),
                )
            }
            AuxTabType::BotPanel { bot_id } => {
                let summary = self.store.read(cx).bot_summary(bot_id).cloned();
                let title = summary
                    .as_ref()
                    .map(|s| SharedString::from(s.bot.name.clone()))
                    .unwrap_or_else(|| tr!(cx, "bot.section_title"));
                let working = summary.as_ref().is_some_and(|s| s.active_run_count > 0);
                let needs_you = summary.as_ref().map_or(0, |s| s.needs_you_count);

                (
                    title,
                    working,
                    IconName::Bot,
                    needs_you,
                    format!("bot-{}", bot_id.as_str()),
                )
            }
        };

        let tab_id_select = tab.id.clone();
        let tab_id_close = tab.id.clone();
        let tab_id_mid = tab.id.clone();
        let parent_select = parent_id.cloned();
        let parent_close = parent_id.cloned();
        let parent_mid = parent_id.cloned();
        let store_select = self.store.clone();
        let store_close = self.store.clone();
        let store_mid = self.store.clone();

        let leading = if is_working {
            DotPulseSpinner::new(SharedString::from(format!(
                "right-tab-spinner-{tab_dom_id}"
            )))
            .size(px(4.5))
            .color(theme.accent)
            .into_any_element()
        } else {
            Icon::new(tab_icon)
                .size(px(11.5))
                .color(if is_active {
                    theme.accent
                } else {
                    theme.fg_muted
                })
                .into_any_element()
        };

        let mut pill = TabPill::new(format!("right-sidebar-tab-{tab_dom_id}"), title)
            .selected(is_active)
            .min_width(px(TAB_PILL_MIN_WIDTH_PX))
            .max_width(px(TAB_PILL_MAX_WIDTH_PX))
            .leading(leading)
            .on_middle_click(move |_ev, _window, cx| {
                if let Some(pid) = parent_mid.as_ref() {
                    store_mid.update(cx, |store, cx| {
                        store.close_right_panel_tab(pid, &tab_id_mid, cx);
                    });
                }
            })
            .on_select(cx.listener(move |this, _ev, _window, cx| {
                if let Some(pid) = parent_select.as_ref() {
                    let was_active = this.panel_state.active_tab.as_ref() == Some(&tab_id_select);
                    store_select.update(cx, |store, cx| {
                        store.select_right_panel_tab(pid, tab_id_select.clone(), cx);
                    });

                    if was_active && this.scroll_active_tab_into_view_if_clipped() {
                        cx.notify();
                    }

                    let weak_self = cx.weak_entity();
                    let window_handle = this.window_handle;

                    cx.defer(move |cx| {
                        let Some(panel) = weak_self.upgrade() else {
                            return;
                        };

                        let _ = window_handle.update(cx, |_, window, cx| {
                            panel.update(cx, |panel, cx| {
                                panel.focus_active_side_input(window, cx);
                            });
                        });
                    });
                }
            }))
            .close_button(
                format!("right-sidebar-tab-close-{tab_dom_id}"),
                tr!(cx, "side_chat.close_tab"),
                move |_ev, _window, cx| {
                    if let Some(pid) = parent_close.as_ref() {
                        store_close.update(cx, |store, cx| {
                            store.close_right_panel_tab(pid, &tab_id_close, cx);
                        });
                    }
                },
            );

        if badge_count > 0 {
            pill = pill.badge(Badge::new(badge_count.to_string()).tone(UiTone::Warn));
        }

        pill
    }

    fn render_empty_body(&self, cx: &mut Context<Self>) -> EmptyState {
        let theme = cx.theme();
        let hidden = self.panel_state.hidden_side_chats();
        let parent_id = self.parent_chat.as_ref().map(|p| p.chat_id.clone());

        let mut empty = EmptyState::new(IconName::PanelRight, tr!(cx, "side_chat.empty_title"))
            .icon_tile()
            .fill_parent()
            .description(tr!(cx, "side_chat.empty_desc"))
            .description_max_width(px(280.0))
            .action(
                Button::new("right-sidebar-empty-new-btn", tr!(cx, "side_chat.new_tab"))
                    .variant(ButtonVariant::Primary)
                    .size(UiSize::Sm)
                    .icon(IconName::Plus)
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.create_new_side_tab(window, cx);
                    })),
            );

        if !hidden.is_empty()
            && let Some(pid) = parent_id
        {
            let mut rows_scroll =
                ScrollArea::bounded("right-sidebar-hidden-list-scroll", px(220.0))
                    .debug_selector(|| "right-sidebar-hidden-list-scroll".to_string())
                    .gap(px(4.0));

            for entry in hidden {
                let side_id = entry.chat_id.clone();
                let side_id_del = entry.chat_id.clone();
                let pid_open = pid.clone();
                let pid_del = pid.clone();
                let store_open = self.store.clone();
                let title = display_side_chat_title(entry, cx);
                let title_del = title.to_string();
                let hover_bg = theme.bg_control;
                let fg_muted = theme.fg_muted;

                rows_scroll = rows_scroll.child(
                    div()
                        .id(SharedString::from(format!(
                            "right-sidebar-hidden-row-{}",
                            side_id.as_str()
                        )))
                        .debug_selector({
                            let id = side_id.as_str().to_string();
                            move || format!("right-sidebar-hidden-row-{id}")
                        })
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .pad_xy(8.0, 6.0)
                        .rounded(px(7.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(move |_ev, _window, cx| {
                            store_open.update(cx, |store, cx| {
                                store.open_side_chat_tab(&pid_open, &side_id, cx);
                            });
                        })
                        .child(
                            h_stack(6.0)
                                .flex_min_w_0()
                                .child(
                                    Icon::new(IconName::GitBranch)
                                        .size(px(12.0))
                                        .color(fg_muted),
                                )
                                .child(text_el(12.0, theme.fg_primary, title).ellipsis()),
                        )
                        .child(
                            IconButton::new(
                                SharedString::from(format!(
                                    "right-sidebar-hidden-delete-{}",
                                    side_id_del.as_str()
                                )),
                                IconName::Trash,
                            )
                            .size(UiSize::Xs)
                            .ghost()
                            .tooltip(tooltip_text(tr!(cx, "side_chat.delete")))
                            .on_click(cx.listener(
                                move |_this, _ev, _window, cx| {
                                    cx.stop_propagation();

                                    cx.emit(RightSidebarEvent::RequestDeleteSideChat {
                                        parent_chat_id: pid_del.clone(),
                                        side_chat_id: side_id_del.clone(),
                                        title: title_del.clone(),
                                    });
                                },
                            )),
                        ),
                );
            }

            let list = v_stack(4.0)
                .w_full()
                .max_w(px(300.0))
                .mt(px(12.0))
                .pt(px(12.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .child(
                    text_el(
                        11.0,
                        theme.fg_muted,
                        tr!(cx, "side_chat.hidden_section_title"),
                    )
                    .font_weight(FontWeight::MEDIUM)
                    .mb(px(4.0)),
                )
                .child(rows_scroll);

            empty = empty.footer(list);
        }

        empty
    }
}

impl Render for RightSidebarPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if let Some(remote_key) = &self.remote_bot {
            self.remote_bot_panes
                .get(remote_key)
                .cloned()
                .map_or_else(|| div().into_any_element(), IntoElement::into_any_element)
        } else if let Some(pane) = self
            .panel_state
            .active_side_chat_id()
            .and_then(|id| self.side_panes.get(id))
            .map(|hosted| hosted.pane.clone())
        {
            pane.into_any_element()
        } else if let Some(bot_pane) = self
            .panel_state
            .active_bot_panel_id()
            .and_then(|id| self.bot_panes.get(id))
            .cloned()
        {
            bot_pane.into_any_element()
        } else {
            self.render_empty_body(cx).into_any_element()
        };

        let tab_strip = self.render_tab_strip(window, cx);
        let theme = cx.theme();

        div()
            .id("right-sidebar-pane")
            .debug_selector(|| "right-sidebar-pane".to_string())
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(theme.bg_frame)
            .child(tab_strip)
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pb(px(INSET_MARGIN))
                    .child(InsetCanvas::new().child(body)),
            )
    }
}

fn display_side_chat_title(entry: &SideChatEntry, cx: &gpui::App) -> SharedString {
    let raw = entry.effective_title().trim();

    if raw.is_empty() {
        tr!(cx, "side_chat.default_tab_title")
    } else {
        SharedString::from(raw.to_string())
    }
}
