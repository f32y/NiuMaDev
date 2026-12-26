//! Per-chat auxiliary right sidebar shell hosting multi-tab `AuxTab` panes.
//!
//! Designed with explicit `parent_chat_id` scoping so future multi-pane layouts can mount an
//! independent `RightSidebarPane` per visible chat pane. Observes `AppState` strictly via
//! `right_panel_revision` and isolates hosted tabs inside `PaneSlot`.

mod side_chat_pane;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::{
    Anchor, AnimationExt, AnyWindowHandle, AppContext, Context, Entity, EventEmitter, FocusHandle,
    FontWeight, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Render,
    ScrollEvent, ScrollHandle, SharedString, SpringAnimation, SpringPlayback,
    StatefulInteractiveElement, Styled, Subscription, Window, WindowControlArea, canvas, div,
    point, px,
};
use nmd_app_core::{LifecycleEffect, LifecycleRequest, ToastMessage};
use nmd_base::id::{BotId, ChatId, TranscriptItemId};
use nmd_chat_ui::ChatViewEvent;
use nmd_i18n::tr;
use nmd_protocol::chat::RewoundPromptDraft;
use nmd_storage::provider::ProviderConfig;
use nmd_ui::{
    ActiveTheme, Badge, Button, ButtonVariant, CollapsiblePaneMotion, ContextMenuItem,
    DotPulseSpinner, EdgeFadeMask, Icon, IconButton, IconName, InsetCanvas, PopoverMenu, Scrollbar,
    UiSize, UiTone, apply_vertical_wheel_to_horizontal_scroll, tooltip_text,
};

use self::side_chat_pane::{SideChatPane, SideChatPaneEvent, SideChatPaneInit};
use super::app_actions::{AppActions, emit_err_toast};
use super::bot_panel::BotPanelView;
use super::settings_helpers::observe_theme_locale;
use super::topbar_view::{topbar_left_inset_px, topbar_right_cluster_reserve_px};
use super::workspace_view::trust_modal_host::PendingTrustApproval;
use super::{INSET_MARGIN, ShellOverlayState};
use crate::app_state::{AppState, AuxTab, AuxTabType, ChatRightPanelState, SideChatEntry};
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
}

struct HostedSideChat {
    parent_chat_id: ChatId,
    pane: Entity<SideChatPane>,
    _sub: Subscription,
}

pub(crate) struct RightSidebarPane {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    parent_chat: Option<ParentChatContext>,
    panel_state: ChatRightPanelState,
    last_right_panel_revision: u64,
    last_bots_revision: u64,
    sidebar_open: bool,
    sidebar_width_px: u32,
    last_sidebar_width_revision: u64,
    animate_left_inset: bool,
    tabs_scroll_handle: ScrollHandle,
    tabs_fade_edges: (bool, bool),
    tabs_fade_edges_painted: Rc<Cell<(bool, bool)>>,
    side_panes: HashMap<ChatId, HostedSideChat>,
    bot_panes: HashMap<BotId, Entity<BotPanelView>>,
    bot_tab_badges: Vec<(BotId, String, u32, bool)>,
    pending_prompts: HashMap<ChatId, String>,
    pending_quotes: HashMap<ChatId, Vec<String>>,
    window_handle: AnyWindowHandle,
    window_visible: bool,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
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
        ) = {
            let s = store.read(cx);

            (
                s.right_panel_revision(),
                s.bots_revision(),
                s.sidebar_open(),
                s.sidebar_width().round() as u32,
                s.sidebar_width_revision(),
                s.window_runtime().clone(),
            )
        };

        let window_visible = window_runtime.read(cx).window_visible();

        let store_sub = cx.observe(&store, |this, _store, cx| {
            this.sync_from_store_if_needed(cx);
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

        #[cfg_attr(
            not(any(target_os = "windows", target_os = "macos")),
            allow(unused_mut)
        )]
        let mut subscriptions = vec![store_sub, window_runtime_sub, theme_sub, locale_sub];

        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let is_fullscreen = {
            let is_fullscreen = window.is_fullscreen();

            let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
                let next_fullscreen = window.is_fullscreen();

                if this.is_fullscreen != next_fullscreen {
                    this.is_fullscreen = next_fullscreen;

                    let affects_layout = if cfg!(target_os = "windows") {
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

            is_fullscreen
        };

        Self {
            store,
            overlays,
            parent_chat: None,
            panel_state: ChatRightPanelState::default(),
            last_right_panel_revision,
            last_bots_revision,
            sidebar_open,
            sidebar_width_px,
            last_sidebar_width_revision,
            animate_left_inset: false,
            tabs_scroll_handle: ScrollHandle::new(),
            tabs_fade_edges: (false, false),
            tabs_fade_edges_painted: Rc::new(Cell::new((false, false))),
            side_panes: HashMap::new(),
            bot_panes: HashMap::new(),
            bot_tab_badges: Vec::new(),
            pending_prompts: HashMap::new(),
            pending_quotes: HashMap::new(),
            window_handle: window.window_handle(),
            window_visible,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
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

    pub(crate) fn flush_pending_drafts(&mut self, cx: &mut gpui::App) {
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

    pub(crate) fn contains_focused(&self, window: &Window, cx: &gpui::App) -> bool {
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
                        self.defer_focus_side_input(pane.read(cx).input_focus_handle(cx), true, cx);
                    }
                    inserted
                }
                (None, Some(window)) => {
                    let handle = pane.read(cx).input_focus_handle(cx);
                    window.focus(&handle, cx);
                    false
                }
                (None, None) => {
                    self.defer_focus_side_input(pane.read(cx).input_focus_handle(cx), false, cx);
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

    fn defer_focus_side_input(
        &self,
        focus_handle: FocusHandle,
        notify_ime: bool,
        cx: &mut Context<Self>,
    ) {
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let _ = window_handle.update(cx, |_, window, cx| {
                if notify_ime {
                    window.notify_text_input_changed(&focus_handle);
                }
                window.focus(&focus_handle, cx);
            });
        });
    }

    fn reset_tabs_scroll_state(&mut self) {
        self.tabs_scroll_handle.set_offset(point(px(0.0), px(0.0)));
        self.tabs_fade_edges = (false, false);
        self.tabs_fade_edges_painted.set((false, false));
    }

    fn scroll_active_tab_into_view(&mut self) {
        if let Some(active_id) = self.panel_state.active_tab.as_ref()
            && let Some(idx) = self
                .panel_state
                .open_tabs
                .iter()
                .position(|tab| &tab.id == active_id)
        {
            self.tabs_scroll_handle.scroll_to_item(idx);
        } else if self.panel_state.open_tabs.is_empty() {
            self.reset_tabs_scroll_state();
        }
    }

    /// Scrolls the active tab into view only when the tab strip overflows and the active pill
    /// is currently clipped at either edge, avoiding redundant redraws on repeated clicks.
    fn scroll_active_tab_into_view_if_clipped(&self) -> bool {
        if f32::from(self.tabs_scroll_handle.max_offset().x) <= 0.5 {
            return false;
        }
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

        let viewport = self.tabs_scroll_handle.bounds();
        let offset_x = self.tabs_scroll_handle.offset().x;

        let clipped = self
            .tabs_scroll_handle
            .bounds_for_item(idx)
            .is_none_or(|bounds| {
                bounds.left() + offset_x < viewport.left()
                    || bounds.right() + offset_x > viewport.right()
            });

        if clipped {
            self.tabs_scroll_handle.scroll_to_item(idx);
        }

        clipped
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
    pub(crate) fn tabs_scroll_handle_for_test(&self) -> ScrollHandle {
        self.tabs_scroll_handle.clone()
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

    pub(crate) fn active_side_chat_working(&self, cx: &gpui::App) -> bool {
        let Some(active_id) = self.panel_state.active_side_chat_id() else {
            return false;
        };
        self.side_panes
            .get(active_id)
            .is_some_and(|hosted| hosted.pane.read(cx).is_working())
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
        text: String,
        optimistic_id: Option<TranscriptItemId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(hosted) = self.side_panes.get(side_chat_id) {
            hosted.pane.update(cx, |pane, cx| {
                pane.complete_trust_prompt(provider, text, optimistic_id, cx);
            });
        }
    }

    pub(crate) fn cancel_trust_prompt(
        &mut self,
        side_chat_id: &ChatId,
        optimistic_id: Option<TranscriptItemId>,
        cx: &mut Context<Self>,
    ) {
        if let Some(hosted) = self.side_panes.get(side_chat_id) {
            hosted
                .pane
                .update(cx, |pane, cx| pane.cancel_trust_prompt(optimistic_id, cx));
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

        let task = self
            .store
            .update(cx, |store, cx| store.create_side_chat(&parent_id, None, cx));
        let window_handle = window.window_handle();

        cx.spawn(async move |this, cx| match task.await {
            Ok(entry) => {
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.ensure_pane_mounted(&entry, cx);
                        this.focus_active_side_input(window, cx);
                    });
                });
            }
            Err(err) => {
                let _ = this.update(cx, |this, cx| {
                    emit_err_toast(&this.overlays, ToastMessage::SideChatCreateFailed, err, cx);
                });
            }
        })
        .detach();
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

        self.cleanup_deleted_side_chat(&side_chat_id, cx);

        AppActions::new(&self.store, &self.overlays).execute_lifecycle(
            LifecycleEffect::DeleteSideChat {
                parent_chat_id,
                side_chat_id,
            },
            None,
            cx,
        );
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
        let active_bot_id = if self.window_visible && self.panel_state.open {
            self.panel_state.active_bot_panel_id()
        } else {
            None
        };

        for (bot_id, pane) in &self.bot_panes {
            let is_active = active_bot_id == Some(bot_id);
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
                self.defer_focus_side_input(pane.read(cx).input_focus_handle(cx), true, cx);
            }
        }

        pane
    }

    fn render_tab_strip(&self, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let parent_id = self.parent_chat.as_ref().map(|p| p.chat_id.clone());
        let hidden_chats = self.panel_state.hidden_side_chats();
        let hidden_count = hidden_chats.len();

        let scroll_handle = self.tabs_scroll_handle.clone();
        let wheel_handle = self.tabs_scroll_handle.clone();
        let tabs_view_id = cx.entity_id();

        let mut tabs_row = div()
            .id("right-sidebar-tabs-scroll")
            .debug_selector(|| "right-sidebar-tabs-scroll".to_string())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .size_full()
            .overflow_x_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&scroll_handle)
            .on_scroll(move |event: &ScrollEvent, _window, cx| {
                apply_vertical_wheel_to_horizontal_scroll(
                    &wheel_handle,
                    event,
                    false,
                    tabs_view_id,
                    cx,
                );
            });

        for tab in &self.panel_state.open_tabs {
            tabs_row = tabs_row.child(self.render_tab_pill(tab, parent_id.as_ref(), cx));
        }

        let theme = cx.theme();
        let fg_muted = theme.fg_muted;
        let bg_frame = theme.bg_frame;

        let mut tabs_viewport = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden();

        if self.panel_state.open_tabs.is_empty() {
            tabs_row = tabs_row.child(
                div()
                    .px(px(6.0))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(fg_muted)
                    .truncate()
                    .child(tr!(cx, "side_chat.panel_title")),
            );

            tabs_viewport = tabs_viewport.child(tabs_row);
        } else {
            let (show_left_fade, show_right_fade) = self.tabs_fade_edges;
            let edge_handle = self.tabs_scroll_handle.clone();
            let edge_painted = Rc::clone(&self.tabs_fade_edges_painted);
            let weak_edges = cx.weak_entity();

            let edge_sync = canvas(
                |_, _, _| {},
                move |_bounds, _, _window, cx| {
                    let max_x = f32::from(edge_handle.max_offset().x);
                    let scrolled_px =
                        (-f32::from(edge_handle.offset().x)).clamp(0.0, max_x.max(0.0));
                    let next_edges = (
                        max_x > 0.5 && scrolled_px > 1.0,
                        max_x > 0.5 && (max_x - scrolled_px) > 1.0,
                    );

                    if edge_painted.get() == next_edges {
                        return;
                    }

                    edge_painted.set(next_edges);
                    let weak = weak_edges.clone();

                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if this.tabs_fade_edges != next_edges {
                                this.tabs_fade_edges = next_edges;
                                cx.notify();
                            }
                        });
                    });
                },
            )
            .absolute()
            .inset_0();

            let tabs_scrollbar = Scrollbar::horizontal(self.tabs_scroll_handle.clone())
                .id("right-sidebar-tabs-scrollbar")
                .thin();
            tabs_viewport = tabs_viewport.child(tabs_row).child(edge_sync);

            if show_left_fade {
                tabs_viewport = tabs_viewport.child(
                    div()
                        .debug_selector(|| "right-sidebar-tabs-fade-left".to_string())
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(px(TAB_EDGE_FADE_WIDTH_PX))
                        .child(EdgeFadeMask::left(bg_frame, px(TAB_EDGE_FADE_WIDTH_PX))),
                );
            }

            if show_right_fade {
                tabs_viewport = tabs_viewport.child(
                    div()
                        .debug_selector(|| "right-sidebar-tabs-fade-right".to_string())
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .right_0()
                        .w(px(TAB_EDGE_FADE_WIDTH_PX))
                        .child(EdgeFadeMask::right(bg_frame, px(TAB_EDGE_FADE_WIDTH_PX))),
                );
            }

            tabs_viewport = tabs_viewport.child(tabs_scrollbar);
        }

        let mut right_actions = div()
            .flex()
            .items_center()
            .gap(px(2.0))
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        right_actions = right_actions.child(
            div()
                .id("right-sidebar-new-tab-btn")
                .debug_selector(|| "right-sidebar-new-tab-btn".to_string())
                .child(
                    IconButton::new("right-sidebar-new-tab-icon", IconName::Plus)
                        .size(UiSize::Xs)
                        .ghost()
                        .tooltip(tooltip_text(tr!(cx, "side_chat.new_tab")))
                        .on_click(cx.listener(|this, _ev, window, cx| {
                            this.create_new_side_tab(window, cx);
                        })),
                ),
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
                    div()
                        .id("right-sidebar-hidden-history-trigger")
                        .debug_selector(|| "right-sidebar-hidden-history-trigger".to_string())
                        .child(
                            IconButton::new("right-sidebar-hidden-history-btn", IconName::History)
                                .size(UiSize::Xs)
                                .ghost()
                                .tooltip(tooltip_text(history_tip)),
                        ),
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
                            .with_icon(IconName::Sparkles),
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
                div()
                    .id("right-sidebar-maximize-btn")
                    .debug_selector(|| "right-sidebar-maximize-btn".to_string())
                    .child(
                        IconButton::new("right-sidebar-maximize-icon", max_icon)
                            .size(UiSize::Xs)
                            .ghost()
                            .tooltip(tooltip_text(max_tip))
                            .on_click(move |_ev, _window, cx| {
                                cx.stop_propagation();
                                store_max.update(cx, |store, cx| {
                                    store.toggle_right_panel_maximized(&parent_id_max, cx);
                                });
                            }),
                    ),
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
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .child(tabs_viewport)
                    .child(right_actions),
            );

        if cfg!(any(target_os = "macos", target_os = "windows")) {
            strip = strip.window_control_area(WindowControlArea::Drag);
        }

        strip
    }

    fn render_tab_pill(
        &self,
        tab: &AuxTab,
        parent_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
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
                    IconName::Sparkles,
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

        let bg = if is_active {
            theme.bg_canvas
        } else {
            theme.bg_panel.opacity(0.0)
        };

        let hover_bg = if is_active {
            theme.bg_canvas
        } else {
            theme.bg_control
        };

        let text_color = if is_active {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let close_fg = theme.fg_muted;
        let close_hover_bg = theme.bg_control;

        div()
            .id(SharedString::from(format!(
                "right-sidebar-tab-{tab_dom_id}"
            )))
            .debug_selector({
                let dom_id = tab_dom_id.clone();
                move || format!("right-sidebar-tab-{dom_id}")
            })
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(5.0))
            .h(px(28.0))
            .min_w(px(TAB_PILL_MIN_WIDTH_PX))
            .max_w(px(TAB_PILL_MAX_WIDTH_PX))
            .pl(px(10.0))
            .pr(px(5.0))
            .rounded_full()
            .cursor_pointer()
            .bg(bg)
            .when(is_active, |el| {
                el.border_1().border_color(theme.border_subtle)
            })
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_mouse_down(MouseButton::Middle, move |_ev, _window, cx| {
                cx.stop_propagation();

                if let Some(pid) = parent_mid.as_ref() {
                    store_mid.update(cx, |store, cx| {
                        store.close_right_panel_tab(pid, &tab_id_mid, cx);
                    });
                }
            })
            .on_click(cx.listener(move |this, _ev, _window, cx| {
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
            .child(if is_working {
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
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(11.5))
                    .line_height(px(16.0))
                    .font_weight(if is_active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(text_color)
                    .truncate()
                    .child(title),
            )
            .when(badge_count > 0, |el| {
                el.child(Badge::new(badge_count.to_string()).tone(UiTone::Warn))
            })
            .child(
                div()
                    .id(SharedString::from(format!(
                        "right-sidebar-tab-close-{tab_dom_id}"
                    )))
                    .debug_selector(move || format!("right-sidebar-tab-close-{tab_dom_id}"))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(18.0))
                    .rounded_full()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(move |s| s.bg(close_hover_bg))
                    .tooltip(tooltip_text(tr!(cx, "side_chat.close_tab")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev, _window, cx| {
                        cx.stop_propagation();

                        if let Some(pid) = parent_close.as_ref() {
                            store_close.update(cx, |store, cx| {
                                store.close_right_panel_tab(pid, &tab_id_close, cx);
                            });
                        }
                    })
                    .child(Icon::new(IconName::X).size(px(11.0)).color(close_fg)),
            )
    }

    fn render_empty_body(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        let hidden = self.panel_state.hidden_side_chats();
        let parent_id = self.parent_chat.as_ref().map(|p| p.chat_id.clone());

        let mut container = div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(12.0))
            .size_full()
            .px(px(20.0))
            .py(px(24.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(40.0))
                    .rounded(px(10.0))
                    .bg(theme.bg_control)
                    .child(
                        Icon::new(IconName::PanelRight)
                            .size(px(18.0))
                            .color(theme.fg_muted),
                    ),
            )
            .child(
                div()
                    .text_size(px(13.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.fg_primary)
                    .text_center()
                    .child(tr!(cx, "side_chat.empty_title")),
            )
            .child(
                div()
                    .max_w(px(280.0))
                    .text_size(px(12.0))
                    .line_height(px(18.0))
                    .text_color(theme.fg_muted)
                    .text_center()
                    .child(tr!(cx, "side_chat.empty_desc")),
            )
            .child(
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
            let mut list = div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .max_w(px(300.0))
                .mt(px(12.0))
                .pt(px(12.0))
                .border_t_1()
                .border_color(theme.border_subtle)
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_muted)
                        .mb(px(4.0))
                        .child(tr!(cx, "side_chat.hidden_section_title")),
                );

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

                list = list.child(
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
                        .px(px(8.0))
                        .py(px(6.0))
                        .rounded(px(7.0))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .on_click(move |_ev, _window, cx| {
                            store_open.update(cx, |store, cx| {
                                store.open_side_chat_tab(&pid_open, &side_id, cx);
                            });
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .flex_1()
                                .min_w_0()
                                .child(Icon::new(IconName::Sparkles).size(px(12.0)).color(fg_muted))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(px(12.0))
                                        .text_color(theme.fg_primary)
                                        .truncate()
                                        .child(title),
                                ),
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
                                move |this, _ev, _window, cx| {
                                    cx.stop_propagation();

                                    AppActions::new(&this.store, &this.overlays).request_lifecycle(
                                        LifecycleRequest::DeleteSideChat {
                                            parent_chat_id: pid_del.clone(),
                                            side_chat_id: side_id_del.clone(),
                                            title: title_del.clone(),
                                        },
                                        None,
                                        cx,
                                    );
                                },
                            )),
                        ),
                );
            }

            container = container.child(list);
        }

        container
    }
}

impl Render for RightSidebarPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if let Some(pane) = self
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
                div()
                    .flex()
                    .flex_col()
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
