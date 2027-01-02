//! Primary workspace surface inside the inset canvas: renders `WelcomeEmptyView`,
//! `HibernatedChatView`, or the active chat layout (`ChatView` + `ComposerView` + `StatusBar`)
//! mounted as flat parallel `PaneSlot` islands.

pub(crate) mod chat_session_host;
pub(crate) mod trust_modal_host;

mod chat_activity;
mod empty_states;
mod events;
mod external_sync;
mod focus_routing;
mod git_poller;
mod prompt_pipeline;
mod remote_host;
mod session_warming;
mod sheets;
mod terminals;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, IntoElement,
    ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task, WeakEntity, Window,
    div, px,
};
use nmd_app_core::{LifecycleEffect, LifecycleRequest, ToastMessage};
use nmd_base::id::{BotId, ChatId, DeviceId, ProviderId, SubagentId, TerminalId, WorkspaceId};
use nmd_chat_core::{PrependOutcome, PrependRejectReason, TranscriptStreamKey};
use nmd_chat_ui::{
    BackgroundTaskSheet, ChatTranscriptHost, ChatView, ExternalSyncBannerHandlers, MinimapView,
    RunningItemsTrayEvent, RunningItemsTrayView, release_owner_media_pins,
    render_external_sync_banner,
};
use nmd_i18n::UiLocale;
use nmd_protocol::chat::{ChatPhase, SlashCommand, ViewSlots};
use nmd_protocol::state::ChatWidthPreference;
use nmd_protocol::terminal::{DEFAULT_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT};
use nmd_protocol::workspace::{ExternalChatSyncState, WorkspaceGitBranch};
use nmd_remote::HostConnectionState;
use nmd_remote_core::protocol::RemoteComposerMetaPayload;
#[cfg(test)]
use nmd_terminal::{TerminalEventReceiver, TerminalSession};
#[cfg(test)]
use nmd_terminal_ui::{TerminalPane, WakeReceiver, WakeSignal};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, CollapsiblePane, InsetCanvas, PaneEdge, PaneSlot,
    ResizableSplit, StyledExt, Theme, v_flex,
};

use self::chat_session_host::WindowRuntimeMirror;
use self::prompt_pipeline::AuthRequiredOverride;
use self::terminals::HostedTerminal;
use self::trust_modal_host::WorkspaceTrustModalHost;
use crate::app_runtime::AppRuntime;
use crate::app_state::{
    ActiveContentSlice, ActiveSurface, AppState, ChatSummary, HostTarget,
    RIGHT_PANEL_DEFAULT_RATIO, RemotePeersStore, RightPanelSizing, SideChatEntry, TerminalSummary,
    WindowRuntimeState, resolve_right_panel_split_bounds,
};
use crate::memory_diagnostics::WorkspaceUiMemorySnapshot;
use crate::views::app_actions::{AppActions, PendingTrustCheck, emit_err_toast};
use crate::views::chat_stream::{
    ChatStreamAttachment, StreamAttachmentEvent, prepend_history_page, spawn_chat_view,
};
use crate::views::composer_view::{ComposerSessionState, ComposerView};
use crate::views::right_sidebar::{ParentChatContext, RightSidebarEvent, RightSidebarPane};
use crate::views::status_bar::StatusBar;
use crate::views::subagent_sheet::SubagentSheet;
use crate::views::terminal_panes::TerminalDrawerPane;
use crate::views::topbar_view::{TopbarView, sidebar_occupied_width_px};
use crate::views::{INSET_MARGIN, ShellOverlayState};
use crate::window::TITLEBAR_HEIGHT;

const STATUS_BAR_SLOT_HEIGHT: f32 = 34.0;
const BUSY_GIT_BRANCH_POLL_INTERVAL: Duration = Duration::from_secs(6);
const EXTERNAL_SYNC_FOCUS_THROTTLE: Duration = Duration::from_secs(2);

struct CachedChatEntry {
    pane: Entity<ChatView>,
    _pane_sub: Subscription,
    stream: ChatStreamAttachment,
}

#[derive(Default)]
struct ChatWorkspaceState {
    auth_override: Option<AuthRequiredOverride>,
    reconnecting_auth: bool,
    pending_trust_check: Option<PendingTrustCheck>,
    pending_trust_approval: Option<Task<()>>,
    reloading_external: bool,
    open_subagent_id: Option<SubagentId>,
}

impl ChatWorkspaceState {
    fn is_empty(&self) -> bool {
        self.auth_override.is_none()
            && !self.reconnecting_auth
            && self.pending_trust_check.is_none()
            && self.pending_trust_approval.is_none()
            && !self.reloading_external
            && self.open_subagent_id.is_none()
    }
}

#[derive(Default)]
struct WorkspaceRevisions {
    terminal_prefs: u64,
    data: u64,
    drawer_height: u64,
    right_panel: u64,
    right_panel_width: u64,
    provider_models_refreshing: u64,
    remote_peers: u64,
}

struct RightPanelUi {
    open: bool,
    maximized: bool,
    sizing: RightPanelSizing,
    animate: bool,
}

impl RightPanelUi {
    fn flags_for_chat(store: &AppState, chat_id: Option<&ChatId>) -> (bool, bool) {
        chat_id
            .map(|id| {
                (
                    store.is_right_panel_open(id),
                    store.is_right_panel_maximized(id),
                )
            })
            .unwrap_or((false, false))
    }

    fn sync(&mut self, store: &AppState, chat_id: Option<&ChatId>, suppress_animate: bool) -> bool {
        let (next_open, next_max) = Self::flags_for_chat(store, chat_id);
        let changed = self.open != next_open || self.maximized != next_max;
        let involves_max = self.maximized || next_max;

        if suppress_animate || involves_max {
            self.animate = false;
        } else if self.open != next_open {
            self.animate = true;
        }

        self.open = next_open;
        self.maximized = next_max;

        changed
    }
}

pub(crate) struct WorkspaceView {
    store: Entity<AppState>,
    remote_peers: Entity<RemotePeersStore>,
    overlays: Entity<ShellOverlayState>,
    topbar: Entity<TopbarView>,
    last_slice: ActiveContentSlice,
    minimap: Entity<MinimapView>,
    chat_host: ChatTranscriptHost,
    composer: Entity<ComposerView>,
    status_bar: Entity<StatusBar>,
    terminal_drawer_pane: Entity<TerminalDrawerPane>,
    terminal_drawer_open: bool,
    animate_terminal_drawer: bool,
    right_sidebar: Entity<RightSidebarPane>,
    right_panel: RightPanelUi,
    pending_side_chat_creates: HashMap<ChatId, Vec<String>>,
    running_items_tray: Entity<RunningItemsTrayView>,
    trust_modal: Entity<WorkspaceTrustModalHost>,
    trust_modal_open: bool,
    minimap_jump_task: Option<Task<()>>,
    earlier_find_task: Option<Task<()>>,
    earlier_find_load_task: Option<(ChatId, Task<()>)>,
    composer_height: Pixels,
    cached_views: HashMap<ChatId, CachedChatEntry>,
    remote_cached_views: HashMap<(DeviceId, ChatId), CachedChatEntry>,
    hosted_terminals: HashMap<TerminalId, HostedTerminal>,
    pending_terminal_pastes: HashMap<TerminalId, String>,
    revs: WorkspaceRevisions,
    active_terminal_id: Option<TerminalId>,
    chat_states: HashMap<ChatId, ChatWorkspaceState>,
    next_trust_check_gen: u64,
    last_external_sync_check_at: Option<Instant>,
    workspace_commands_cache: RefCell<HashMap<(ProviderId, WorkspaceId), Vec<SlashCommand>>>,
    active_chat_id: Option<ChatId>,
    active_remote_host: Option<DeviceId>,
    active_remote_chat: Option<(DeviceId, ChatId)>,
    active_remote_bot: Option<(DeviceId, BotId)>,
    remote_bot_panel_open: bool,
    remote_bot_panel_maximized: bool,
    active_remote_peer_online: bool,
    active_remote_branch: Option<WorkspaceGitBranch>,
    active_remote_empty_summary: Option<(String, HostConnectionState, bool)>,
    remote_attached_epochs: HashMap<(DeviceId, ChatId), u64>,
    remote_composer_meta_cache:
        HashMap<(DeviceId, ChatId), (Option<String>, RemoteComposerMetaPayload)>,
    remote_composer_meta_in_flight: HashSet<(DeviceId, ChatId)>,
    remote_attach_errors: HashMap<(DeviceId, ChatId), String>,
    subagent_sheet: AnimatedPresence<(ChatId, Entity<SubagentSheet>, Subscription)>,
    background_task_sheet: Option<(ChatId, Entity<BackgroundTaskSheet>, Subscription)>,
    last_git_cwd: Option<String>,
    git_poll_task: Option<Task<()>>,
    window_handle: AnyWindowHandle,
    window_runtime: WindowRuntimeMirror,
    window_active: bool,
    #[cfg(test)]
    allow_local_pty_spawn: bool,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        topbar: Entity<TopbarView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let provider_health_store = store.read(cx).provider_health_store().clone();
        let remote_peers = store.read(cx).remote_peers_store().clone();

        let (active_remote_host, remote_peers_rev) = {
            let rp = remote_peers.read(cx);

            let host = match rp.active_target() {
                HostTarget::Remote(id) => Some(id.clone()),
                HostTarget::Local => None,
            };

            (host, rp.revision())
        };

        let (last_slice, revs, right_panel_sizing, window_runtime_entity) = {
            let s = store.read(cx);
            let slice = s.active_content_slice();

            let revs = WorkspaceRevisions {
                terminal_prefs: slice.terminal_prefs_revision,
                data: s.data_revision(),
                drawer_height: s.drawer_height_revision(),
                right_panel: s.right_panel_revision(),
                right_panel_width: s.right_panel_width_revision(),
                provider_models_refreshing: provider_health_store.read(cx).refreshing_revision(),
                remote_peers: remote_peers_rev,
            };

            (
                slice,
                revs,
                s.right_panel_sizing(),
                s.window_runtime().clone(),
            )
        };

        let terminal_drawer_open = slice_drawer_open(&last_slice);

        let (right_open, right_maximized) = RightPanelUi::flags_for_chat(
            store.read(cx),
            last_slice
                .active_chat
                .as_ref()
                .filter(|c| !c.hibernated)
                .map(|c| &c.chat_id),
        );

        let window_handle = window.window_handle();
        let window_runtime = WindowRuntimeMirror::from_entity(&window_runtime_entity, cx);
        let window_active = window.is_window_active();

        let weak_workspace = cx.weak_entity();
        topbar.update(cx, |tb, _| tb.set_workspace(weak_workspace.clone()));

        let minimap = cx.new(MinimapView::new);
        let chat_host = ChatTranscriptHost::new(cx);
        let composer = cx.new(|cx| ComposerView::new(store.clone(), window, cx));
        let status_bar = cx.new(|cx| StatusBar::new(store.clone(), cx));
        let terminal_drawer_pane = cx.new(TerminalDrawerPane::new);

        let right_sidebar =
            cx.new(|cx| RightSidebarPane::new(store.clone(), overlays.clone(), window, cx));

        let initial_chat_width = last_slice.chat_width;
        let running_items_tray = cx.new(|_| RunningItemsTrayView::new(initial_chat_width));
        let overlays_for_trust = overlays.clone();
        let trust_modal = cx.new(|_| WorkspaceTrustModalHost::new(overlays_for_trust));
        let composer_height = composer.read(cx).desired_height(cx);

        let _subscriptions = vec![
            cx.observe(&store, |this, store, cx| {
                this.handle_store_update(store, cx)
            }),
            cx.observe(&remote_peers, |this, _, cx| {
                this.handle_remote_peers_update(cx);
            }),
            cx.observe(&window_runtime_entity, |this, rt, cx| {
                this.sync_window_runtime(*rt.read(cx), cx);
            }),
            cx.observe(&provider_health_store, |this, health, cx| {
                let rev = health.read(cx).refreshing_revision();
                if rev != this.revs.provider_models_refreshing {
                    this.revs.provider_models_refreshing = rev;
                    this.sync_composer_models_refreshing(cx);
                }
            }),
            cx.subscribe(&minimap, |this, _, event, cx| {
                this.handle_minimap_event(event, cx)
            }),
            cx.subscribe_in(&composer, window, |this, _, event, window, cx| {
                this.handle_composer_event(event, window, cx);
            }),
            cx.subscribe(&terminal_drawer_pane, |this, _, action, cx| {
                this.handle_terminal_drawer_action(action, cx);
            }),
            cx.subscribe(&right_sidebar, |this, _, event, cx| match event {
                RightSidebarEvent::ChatViewEvent(ev) => this.handle_chat_view_event(ev, cx),
                RightSidebarEvent::TrustApprovalNeeded(pending) => {
                    this.trust_modal_open = true;
                    this.trust_modal
                        .update(cx, |modal, cx| modal.open(*pending.clone(), cx));
                }
                RightSidebarEvent::DeleteSideChat {
                    parent_chat_id,
                    side_chat_id,
                } => {
                    this.actions(cx).execute_lifecycle(
                        LifecycleEffect::DeleteSideChat {
                            parent_chat_id: parent_chat_id.clone(),
                            side_chat_id: side_chat_id.clone(),
                        },
                        None,
                    );
                }
                RightSidebarEvent::RequestDeleteSideChat {
                    parent_chat_id,
                    side_chat_id,
                    title,
                } => {
                    this.actions(cx).request_lifecycle(
                        LifecycleRequest::DeleteSideChat {
                            parent_chat_id: parent_chat_id.clone(),
                            side_chat_id: side_chat_id.clone(),
                            title: title.clone(),
                        },
                        None,
                    );
                }
            }),
            cx.subscribe(&running_items_tray, |this, _, event, cx| match event {
                RunningItemsTrayEvent::OpenSubagent {
                    chat_id,
                    subagent_id,
                } => this.open_subagent_sheet(chat_id.clone(), subagent_id.clone(), cx),
                RunningItemsTrayEvent::StopSubagent {
                    chat_id,
                    subagent_id,
                } => this.stop_subagent_for_chat(chat_id.clone(), subagent_id.clone(), cx),
                RunningItemsTrayEvent::OpenBackgroundTask { chat_id, task_id } => {
                    this.open_background_task_sheet(chat_id.clone(), task_id.clone(), cx);
                }
                RunningItemsTrayEvent::StopBackgroundTask { chat_id, task_id } => {
                    this.stop_background_task_for_chat(chat_id.clone(), task_id.clone(), cx);
                }
            }),
            cx.subscribe(&trust_modal, |this, _, event, cx| {
                this.trust_modal_open = false;
                this.resolve_workspace_trust(
                    event.pending.clone(),
                    event.approval,
                    event.continue_prompt,
                    cx,
                );
            }),
            cx.observe_global::<Theme>(|this, cx| {
                this.propagate_terminal_appearance(false, cx);
                cx.notify();
            }),
            cx.observe_global::<UiLocale>(|this, cx| {
                this.propagate_terminal_labels(cx);
                this.sync_drawer_pane(cx);
                cx.notify();
            }),
        ];

        let mut pane = Self {
            store,
            remote_peers,
            overlays,
            topbar,
            last_slice,
            minimap,
            chat_host,
            composer,
            status_bar,
            terminal_drawer_pane,
            terminal_drawer_open,
            animate_terminal_drawer: false,
            right_sidebar,
            right_panel: RightPanelUi {
                open: right_open,
                maximized: right_maximized,
                sizing: right_panel_sizing,
                animate: false,
            },
            pending_side_chat_creates: HashMap::new(),
            running_items_tray,
            trust_modal,
            trust_modal_open: false,
            minimap_jump_task: None,
            earlier_find_task: None,
            earlier_find_load_task: None,
            composer_height,
            cached_views: HashMap::new(),
            remote_cached_views: HashMap::new(),
            hosted_terminals: HashMap::new(),
            pending_terminal_pastes: HashMap::new(),
            revs,
            active_terminal_id: None,
            chat_states: HashMap::new(),
            next_trust_check_gen: 0,
            last_external_sync_check_at: None,
            workspace_commands_cache: RefCell::new(HashMap::new()),
            active_chat_id: None,
            active_remote_host,
            active_remote_chat: None,
            active_remote_bot: None,
            remote_bot_panel_open: false,
            remote_bot_panel_maximized: false,
            active_remote_peer_online: false,
            active_remote_branch: None,
            active_remote_empty_summary: None,
            remote_attached_epochs: HashMap::new(),
            remote_composer_meta_cache: HashMap::new(),
            remote_composer_meta_in_flight: HashSet::new(),
            remote_attach_errors: HashMap::new(),
            subagent_sheet: AnimatedPresence::closed(),
            background_task_sheet: None,
            last_git_cwd: None,
            git_poll_task: None,
            window_handle,
            window_runtime,
            window_active,
            #[cfg(test)]
            allow_local_pty_spawn: false,
            _subscriptions,
        };
        pane.sync_active_chat(false, cx);

        pane.sync_active_terminals(cx);
        pane.check_external_sync_in_background(true, cx);

        pane
    }

    fn apply_side_revisions(&mut self, store: &AppState, apply_drawer_height: bool) -> bool {
        let mut should_notify = false;
        let drawer_rev = store.drawer_height_revision();

        if drawer_rev != self.revs.drawer_height {
            self.revs.drawer_height = drawer_rev;
            let live_drawer_height = store.terminal_drawer_height();

            if apply_drawer_height && self.last_slice.terminal_drawer_height != live_drawer_height {
                self.last_slice.terminal_drawer_height = live_drawer_height;
                if self.terminal_drawer_open {
                    self.animate_terminal_drawer = false;
                    should_notify = true;
                }
            }
        }

        let right_width_rev = store.right_panel_width_revision();

        if right_width_rev != self.revs.right_panel_width {
            self.revs.right_panel_width = right_width_rev;
            let live_right_sizing = store.right_panel_sizing();

            if !self.right_panel.sizing.approx_eq(live_right_sizing) {
                self.right_panel.sizing = live_right_sizing;
                self.right_panel.animate = false;
                if self.right_panel.open && !self.right_panel.maximized {
                    should_notify = true;
                }
            }
        }

        let right_panel_rev = store.right_panel_revision();

        if right_panel_rev != self.revs.right_panel {
            self.revs.right_panel = right_panel_rev;

            if self
                .right_panel
                .sync(store, self.active_chat_id.as_ref(), false)
            {
                should_notify = true;
            }
        }

        should_notify
    }

    fn handle_store_update(&mut self, store: Entity<AppState>, cx: &mut Context<Self>) {
        let data_rev = store.read(cx).data_revision();

        if data_rev == self.revs.data {
            if self.apply_side_revisions(store.read(cx), true) {
                cx.notify();
            }
            return;
        }

        self.revs.data = data_rev;
        let next = store.read(cx).active_content_slice();
        let mut synced_chat = false;

        if self.last_slice != next {
            let external_images_changed =
                self.last_slice.auto_load_external_images != next.auto_load_external_images;
            let monitoring_enabled_now = !self.last_slice.monitor_external_session_changes
                && next.monitor_external_session_changes;
            let terminal_prefs_changed = self.revs.terminal_prefs != next.terminal_prefs_revision;
            let structural_unchanged = active_content_non_structural_only(&self.last_slice, &next);

            let entered_workspace = self.last_slice.active_surface != ActiveSurface::Workspace
                && next.active_surface == ActiveSurface::Workspace;
            let switched_chat = self.last_slice.active_chat.as_ref().map(|c| &c.chat_id)
                != next.active_chat.as_ref().map(|c| &c.chat_id);
            let terminal_toggled =
                self.last_slice.active_terminal.is_some() != next.active_terminal.is_some();
            let next_drawer_open = slice_drawer_open(&next);
            let drawer_h_changed =
                self.last_slice.terminal_drawer_height != next.terminal_drawer_height;

            if switched_chat || terminal_toggled || entered_workspace {
                self.animate_terminal_drawer = false;
                self.right_panel.animate = false;
            } else if self.terminal_drawer_open != next_drawer_open {
                self.animate_terminal_drawer = true;
            } else if drawer_h_changed {
                self.animate_terminal_drawer = false;
            }

            self.terminal_drawer_open = next_drawer_open;
            self.last_slice = next;

            if external_images_changed {
                self.propagate_auto_load_external_images(cx);
            }
            if terminal_prefs_changed {
                self.revs.terminal_prefs = self.last_slice.terminal_prefs_revision;
                self.propagate_terminal_appearance(true, cx);
            }

            if !structural_unchanged {
                if self.is_remote_mode() {
                    let chat_width = self.last_slice.chat_width;

                    let panes: Vec<_> = self
                        .remote_cached_views
                        .values()
                        .map(|e| e.pane.clone())
                        .collect();

                    for pane in panes {
                        pane.update(cx, |p, cx| p.set_chat_width(chat_width, cx));
                    }

                    cx.notify();
                } else {
                    self.sync_active_chat(entered_workspace, cx);
                    self.sync_active_terminals(cx);
                    synced_chat = true;

                    if monitoring_enabled_now {
                        self.check_external_sync_in_background(true, cx);
                    }

                    cx.notify();
                }
            }
        } else {
            self.prune_composer_drafts(cx);
        }

        if !synced_chat && self.prune_hosted_terminals(cx) {
            self.sync_drawer_pane(cx);
        }

        let side_notify = self.apply_side_revisions(store.read(cx), false);

        if !synced_chat && side_notify {
            cx.notify();
        }

        self.sync_git_branch_polling(cx);
    }

    /// Captures per-tab GPUI view memory estimates from cached `ChatView` and `TerminalPane` instances.
    pub(crate) fn collect_ui_memory_snapshot(&self, cx: &App) -> WorkspaceUiMemorySnapshot {
        WorkspaceUiMemorySnapshot {
            chat_ui_bytes: self
                .cached_views
                .iter()
                .map(|(id, e)| (id.clone(), e.pane.read(cx).estimate_memory_bytes()))
                .collect(),
            terminal_ui_stats: self
                .hosted_terminals
                .iter()
                .map(|(id, h)| (id.clone(), h.pane.read(cx).estimated_ui_memory_bytes()))
                .collect(),
        }
    }

    pub(crate) fn flush_pending_drafts(&mut self, cx: &mut App) {
        self.composer.update(cx, |c, cx| c.flush_pending_draft(cx));
        self.right_sidebar
            .update(cx, |s, cx| s.flush_pending_drafts(cx));
    }

    pub fn set_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.window_active == active {
            return;
        }

        self.window_active = active;

        if !active {
            self.flush_pending_drafts(cx);
        } else if self.window_runtime.window_visible {
            self.refresh_active_git_branch(cx);
            self.check_external_sync_in_background(false, cx);
        }

        self.sync_git_branch_polling(cx);
    }

    fn sync_window_runtime(&mut self, rt: WindowRuntimeState, cx: &mut Context<Self>) {
        let panes: Vec<_> = self
            .cached_views
            .values()
            .chain(self.remote_cached_views.values())
            .map(|e| e.pane.clone())
            .collect();

        if !self.window_runtime.sync_views(rt, &panes, cx) {
            return;
        }

        let visible = self.window_runtime.window_visible;

        if let Some((_, sheet, _)) = &self.background_task_sheet {
            sheet
                .clone()
                .update(cx, |s, cx| s.set_window_visible(visible, cx));
        }

        self.sync_terminal_visibility(cx);

        if visible {
            self.sync_composer_for_active_chat(cx);
            self.sync_status_bar_metrics_for_active_chat(cx);
            self.refresh_active_git_branch(cx);
        }

        self.sync_git_branch_polling(cx);
    }

    fn propagate_auto_load_external_images(&self, cx: &mut Context<Self>) {
        let enabled = self.last_slice.auto_load_external_images;

        let panes: Vec<_> = self
            .cached_views
            .values()
            .chain(self.remote_cached_views.values())
            .map(|e| e.pane.clone())
            .collect();

        for pane in panes {
            pane.update(cx, |p, cx| p.set_auto_load_external_images(enabled, cx));
        }

        if let Some((_, sheet, _)) = self.active_subagent_sheet() {
            sheet
                .clone()
                .update(cx, |s, cx| s.set_auto_load_external_images(enabled, cx));
        }
    }

    fn sync_status_bar_metrics_for_active_chat(&mut self, cx: &mut Context<Self>) {
        let Some(pane) = self.active_chat_pane() else {
            return;
        };

        let (metrics, phase) = {
            let p = pane.read(cx);
            (p.latest_metrics().cloned(), p.slots().phase)
        };

        self.status_bar.update(cx, |bar, cx| {
            bar.set_phase(phase, cx);
            bar.set_metrics(metrics, cx);
        });
    }

    pub(super) fn active_chat_pane(&self) -> Option<Entity<ChatView>> {
        if let Some(key) = &self.active_remote_chat {
            return self.remote_cached_views.get(key).map(|e| e.pane.clone());
        }

        self.active_chat_id
            .as_ref()
            .and_then(|id| self.cached_views.get(id))
            .map(|e| e.pane.clone())
    }

    pub(super) fn cached_pane_weak(&self, chat_id: &ChatId) -> Option<WeakEntity<ChatView>> {
        if let Some(key) = &self.active_remote_chat
            && &key.1 == chat_id
        {
            return self
                .remote_cached_views
                .get(key)
                .map(|e| e.pane.downgrade());
        }

        self.cached_views.get(chat_id).map(|e| e.pane.downgrade())
    }

    pub(super) fn chat_view_for_chat(
        &self,
        chat_id: &ChatId,
        cx: &App,
    ) -> Option<Entity<ChatView>> {
        self.cached_views
            .get(chat_id)
            .map(|entry| entry.pane.clone())
            .or_else(|| self.right_sidebar.read(cx).side_chat_view(chat_id, cx))
    }

    pub(super) fn sheet_belongs_to_active_chat(
        &self,
        sheet_chat_id: &ChatId,
        active_chat_id: &ChatId,
        cx: &App,
    ) -> bool {
        sheet_chat_id == active_chat_id
            || self
                .right_sidebar
                .read(cx)
                .is_side_chat_of_parent(sheet_chat_id, active_chat_id)
            || self
                .store
                .read(cx)
                .side_chats_for_parent(active_chat_id)
                .iter()
                .any(|entry| &entry.chat_id == sheet_chat_id)
    }

    pub(super) fn defer_focus_when(
        &self,
        resolve: impl FnOnce(&Self, &App) -> Option<FocusHandle> + 'static,
        should_focus: impl FnOnce(&Window, &App) -> bool + 'static,
        cx: &mut Context<Self>,
    ) {
        let weak_self = cx.weak_entity();
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let Some(handle) = weak_self
                .upgrade()
                .and_then(|this| resolve(this.read(cx), cx))
            else {
                return;
            };

            let _ = window_handle.update(cx, |_, window, cx| {
                if should_focus(window, cx) {
                    window.focus(&handle, cx);
                }
            });
        });
    }

    pub(super) fn set_chat_phase(&self, chat_id: &ChatId, phase: ChatPhase, cx: &mut App) {
        self.store
            .update(cx, |s, cx| s.update_chat_phase(chat_id, phase, cx));
    }

    pub(super) fn active_open_drawer(&self) -> Option<&TerminalSummary> {
        self.last_slice
            .active_chat
            .as_ref()
            .is_some_and(|c| !c.hibernated)
            .then(|| {
                self.last_slice
                    .active_chat_drawer
                    .as_ref()
                    .filter(|d| d.is_drawer_open() && !d.hibernated)
            })
            .flatten()
    }

    fn has_active_chat_surface(&self) -> bool {
        self.last_slice.active_surface == ActiveSurface::Workspace
            && self.last_slice.active_terminal.is_none()
    }

    fn unmaximize_right_panel(&self, chat_id: &ChatId, cx: &mut App) {
        if self.right_panel.maximized {
            self.store
                .update(cx, |s, cx| s.set_right_panel_maximized(chat_id, false, cx));
        }
    }

    fn workspace_name_and_root_for_chat(
        &self,
        chat: &ChatSummary,
    ) -> (String, Option<SharedString>) {
        let ws = self.last_slice.active_workspace.as_ref();
        let name = ws.map_or_else(|| chat.cwd.clone(), |ws| ws.name.clone());

        let root = ws
            .map(|ws| SharedString::from(ws.root_path.clone()))
            .or_else(|| {
                (!chat.cwd.trim().is_empty()).then(|| SharedString::from(chat.cwd.clone()))
            });

        (name, root)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_history_jump_load(
        &self,
        chat_id: ChatId,
        before_index: usize,
        target_seq: usize,
        pane_weak: WeakEntity<ChatView>,
        clear_minimap_pending: bool,
        on_loaded: impl FnOnce(&mut ChatView, &mut Context<ChatView>) + 'static,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let request_epoch = pane_weak
            .read_with(cx, |pane, _| pane.window_epoch())
            .unwrap_or(0);

        let load_fut = self.store.read(cx).runtime().load_history_through_seq(
            &chat_id,
            before_index,
            target_seq,
            cx,
        );

        cx.spawn(async move |this, cx| {
            let result = load_fut.await;

            if clear_minimap_pending {
                let _ = this.update(cx, |this, cx| {
                    this.minimap
                        .update(cx, |m, cx| m.set_pending_jump(None, cx));
                });
            }

            if let Ok(prepared) = result {
                let stream = TranscriptStreamKey::Main(chat_id);

                let _ = pane_weak.update(cx, |pane, cx| {
                    let outcome = prepend_history_page(
                        pane,
                        stream,
                        request_epoch,
                        before_index,
                        prepared,
                        cx,
                    );

                    if !matches!(
                        outcome,
                        PrependOutcome::Rejected(
                            PrependRejectReason::StaleEpoch | PrependRejectReason::StreamMismatch
                        )
                    ) {
                        on_loaded(pane, cx);
                    }
                });
            }
        })
    }

    pub(super) fn actions<'a, 'cx>(
        &'a mut self,
        cx: &'a mut Context<'cx, Self>,
    ) -> AppActions<'a, 'cx> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        AppActions::in_workspace(store, overlays, self, cx)
    }

    pub(super) fn spawn_create_side_chat(
        &self,
        parent_chat_id: ChatId,
        window_handle: AnyWindowHandle,
        on_ok: impl FnOnce(&mut Self, SideChatEntry, &mut Window, &mut Context<Self>) + 'static,
        on_err: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let this_ok = cx.weak_entity();
        let this_err = cx.weak_entity();

        AppActions::new(&self.store, &self.overlays, cx).spawn_create_side_chat(
            parent_chat_id,
            window_handle,
            move |entry, window, cx| {
                let _ = this_ok.update(cx, |this, cx| on_ok(this, entry, window, cx));
            },
            move |async_cx| {
                let _ = this_err.update(async_cx, |this, cx| on_err(this, cx));
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn right_sidebar(&self) -> &Entity<RightSidebarPane> {
        &self.right_sidebar
    }

    #[cfg(test)]
    pub(crate) fn hosted_terminal_pane(&self, id: &TerminalId) -> Option<Entity<TerminalPane>> {
        self.hosted_terminals.get(id).map(|e| e.pane.clone())
    }

    #[cfg(test)]
    pub(crate) fn attach_test_terminal_session(
        &mut self,
        terminal_id: TerminalId,
        session: TerminalSession,
        events: TerminalEventReceiver,
        wake: Option<(WakeSignal, WakeReceiver)>,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TerminalPane>> {
        let summary = self.store.read(cx).terminal_by_id(&terminal_id)?.clone();
        let (_, config, term_theme, labels) =
            self.build_terminal_pane_setup(&summary.workspace_id, summary.profile_id.as_ref(), cx);

        Some(self.mount_terminal_session(
            terminal_id,
            summary.workspace_id,
            summary.profile_id,
            session,
            events,
            wake,
            config,
            term_theme,
            labels,
            cx,
        ))
    }

    #[cfg(test)]
    pub(crate) fn cached_chat_count(&self) -> usize {
        self.cached_views.len()
    }

    #[cfg(test)]
    pub(crate) fn composer_view(&self) -> &Entity<ComposerView> {
        &self.composer
    }

    #[cfg(test)]
    pub(crate) fn status_bar(&self) -> &Entity<StatusBar> {
        &self.status_bar
    }

    pub(super) fn active_subagent_sheet(
        &self,
    ) -> Option<&(ChatId, Entity<SubagentSheet>, Subscription)> {
        self.subagent_sheet
            .current()
            .and_then(|(entry, open)| open.then_some(entry))
    }

    pub(super) fn cancel_earlier_find_load(
        &mut self,
        reset_pane_flag: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some((prev_id, _)) = self.earlier_find_load_task.take()
            && reset_pane_flag
            && let Some(entry) = self.cached_views.get(&prev_id)
        {
            entry
                .pane
                .update(cx, |p, cx| p.finish_earlier_find_load(false, cx));
        }
    }

    fn clear_active_chat_surface(&mut self, clear_workspace_status: bool, cx: &mut Context<Self>) {
        if let Some(prev_pane) = self.active_chat_pane() {
            release_owner_media_pins(prev_pane.entity_id(), cx);
        }

        self.active_chat_id = None;

        if clear_workspace_status {
            self.last_git_cwd = None;
        }

        self.minimap_jump_task = None;
        self.earlier_find_task = None;
        self.cancel_earlier_find_load(true, cx);
        self.git_poll_task = None;
        self.right_panel.open = false;
        self.right_panel.maximized = false;
        self.right_panel.animate = false;

        self.right_sidebar
            .update(cx, |p, cx| p.set_parent_chat(None, cx));
        self.close_subagent_sheet(false, false, cx);
        self.overlays.update(cx, |o, cx| {
            o.dismiss_cache_expired_confirm_if_chat_mismatch(None, cx);
        });

        self.minimap.update(cx, |m, cx| m.clear(cx));
        self.chat_host.clear(cx);
        self.clear_running_items_tray(cx);
        self.composer.update(cx, |c, cx| {
            c.sync_session(ComposerSessionState::default(), cx)
        });
        self.prune_composer_drafts(cx);

        self.status_bar.update(cx, |bar, cx| {
            if clear_workspace_status {
                bar.set_has_workspace(false, cx);
                bar.set_git_branch(None, cx);
            }
            bar.set_phase(ChatPhase::Idle, cx);
            bar.set_metrics(None, cx);
        });
    }

    fn sync_active_chat(&mut self, entered_workspace: bool, cx: &mut Context<Self>) {
        self.prune_cached_views(cx);

        let Some(chat) = self.last_slice.active_chat.clone() else {
            self.clear_active_chat_surface(true, cx);
            return;
        };
        if chat.hibernated {
            self.clear_active_chat_surface(false, cx);
            return;
        }

        let chat_id = chat.chat_id.clone();
        let (workspace_name, workspace_root) = self.workspace_name_and_root_for_chat(&chat);
        let switched = self.active_chat_id.as_ref() != Some(&chat_id);

        if switched && let Some(prev_pane) = self.active_chat_pane() {
            release_owner_media_pins(prev_pane.entity_id(), cx);
        }

        if switched
            && self
                .earlier_find_load_task
                .as_ref()
                .is_some_and(|(id, _)| id != &chat_id)
        {
            self.cancel_earlier_find_load(true, cx);
        }

        self.right_panel.sync(
            self.store.read(cx),
            Some(&chat_id),
            switched || entered_workspace,
        );

        self.right_sidebar.update(cx, |p, cx| {
            p.set_parent_chat(
                Some(ParentChatContext {
                    chat_id: chat_id.clone(),
                    workspace_name,
                    workspace_root,
                }),
                cx,
            );
        });

        self.overlays.update(cx, |o, cx| {
            o.dismiss_cache_expired_confirm_if_chat_mismatch(Some(&chat_id), cx);
        });

        let (runtime_ready, chat_width, auto_load) = (
            self.last_slice.runtime_ready,
            self.last_slice.chat_width,
            self.last_slice.auto_load_external_images,
        );

        if self
            .cached_views
            .get(&chat_id)
            .is_none_or(|e| runtime_ready && !e.stream.is_live())
        {
            self.attach_chat_entry(&chat, cx);
        }

        self.active_chat_id = Some(chat_id.clone());

        if let Some(pane) = self.active_chat_pane() {
            let fork_info = self.resolve_fork_banner_info(&chat);

            pane.update(cx, |p, cx| {
                p.set_chat_width(chat_width, cx);
                p.set_auto_load_external_images(auto_load, cx);
                p.set_fork_info(fork_info, cx);
            });

            let (slots, metrics, minimap_state, plan_docked, subagents_docked) = {
                let p = pane.read(cx);

                (
                    p.slots().clone(),
                    p.latest_metrics().cloned(),
                    p.minimap_sync_state(),
                    p.is_plan_docked(),
                    p.is_subagents_docked(),
                )
            };

            let is_live = self.store.read(cx).runtime().is_chat_live(&chat_id);
            let has_ws = self.last_slice.active_workspace.is_some();
            self.minimap
                .update(cx, |m, cx| m.sync_state(minimap_state, cx));
            self.chat_host.bind_chat(&pane, cx);
            self.sync_running_items_tray(&chat_id, &slots, subagents_docked, chat_width, cx);
            self.sync_composer_from_slots(&chat, is_live, &slots, plan_docked, cx);
            self.prune_composer_drafts(cx);

            self.status_bar.update(cx, |bar, cx| {
                bar.set_has_workspace(has_ws, cx);
                bar.set_phase(slots.phase, cx);
                bar.set_metrics(metrics, cx);
            });

            if (switched || entered_workspace) && self.has_active_chat_surface() {
                self.schedule_focus_composer_on_interaction(cx);
            }
            if switched {
                self.check_external_sync_in_background(true, cx);
            }

            if let Some(jump) = self
                .store
                .update(cx, |s, _| s.take_pending_chat_jump(&chat_id))
            {
                let jumped = pane.update(cx, |p, cx| {
                    p.jump_to_search_hit(&jump.item_id, jump.turn, cx)
                });

                if !jumped && let Some(seq) = jump.seq.filter(|&seq| seq >= 0) {
                    let before = pane.read(cx).cursor().start_index;
                    let target_seq = seq as usize;

                    if target_seq < before {
                        let (item_id, turn) = (jump.item_id, jump.turn);

                        self.minimap_jump_task = Some(self.spawn_history_jump_load(
                            chat_id.clone(),
                            before,
                            target_seq,
                            pane.downgrade(),
                            false,
                            move |p, cx| _ = p.jump_to_search_hit(&item_id, turn, cx),
                            cx,
                        ));
                    }
                }
            }
        }

        let has_external_update = self
            .last_slice
            .active_chat_external_sync
            .as_ref()
            .is_some_and(|s| s.chat_id == chat_id && s.status == ExternalChatSyncState::Modified);

        if runtime_ready
            && !has_external_update
            && self
                .store
                .update(cx, |s, _| s.take_pending_warm_chat(&chat_id))
        {
            self.warm_chat_in_background(&chat, cx);
        }

        if self.last_git_cwd.as_deref() != Some(chat.cwd.as_str()) {
            self.last_git_cwd = Some(chat.cwd.clone());
            self.status_bar
                .update(cx, |b, cx| b.set_git_branch(None, cx));
            self.fetch_git_branch(chat.cwd, cx);
        }

        self.sync_subagent_sheet_for_active_chat(&chat_id, chat_width, cx);
        self.sync_git_branch_polling(cx);
    }

    fn attach_chat_entry(&mut self, chat: &ChatSummary, cx: &mut Context<Self>) {
        let chat_id = chat.chat_id.clone();
        let bridge = self.store.read(cx).runtime().clone();
        let chat_width = self.last_slice.chat_width;
        let fork_info = self.resolve_fork_banner_info(chat);
        let (workspace_name, workspace_root) = self.workspace_name_and_root_for_chat(chat);

        let mut view_config = self.window_runtime.chat_view_config(
            workspace_root,
            self.window_handle,
            self.last_slice.auto_load_external_images,
        );
        view_config.side_chat_action_enabled = true;

        let (pane, pane_sub) = if let Some(existing) = self.cached_views.remove(&chat_id) {
            existing.pane.update(cx, |p, cx| {
                view_config.apply(p, cx);
                p.set_fork_info(fork_info, cx);
            });
            (existing.pane, existing._pane_sub)
        } else {
            view_config.image_loader = Some(bridge.image_byte_loader(cx));
            view_config.html_loader = Some(bridge.html_document_loader());

            let pane = spawn_chat_view(
                chat_id.clone(),
                workspace_name,
                chat_width,
                &view_config,
                cx,
            );
            pane.update(cx, |p, cx| p.set_fork_info(fork_info, cx));
            let sub = cx.subscribe(&pane, |this, _, ev, cx| this.handle_chat_view_event(ev, cx));
            (pane, sub)
        };

        let pane_weak = pane.downgrade();
        let (attach_bridge, attach_chat_id) = (bridge.clone(), chat_id.clone());

        let stream = ChatStreamAttachment::attach(
            chat_id.clone(),
            &pane,
            bridge,
            move |this, event, cx| match event {
                StreamAttachmentEvent::Attached(meta) => {
                    if meta.has_unloaded_history {
                        this.spawn_outline_load(
                            attach_bridge.clone(),
                            attach_chat_id.clone(),
                            pane_weak.clone(),
                            cx,
                        );
                    }

                    let sync_title = (!meta.title.trim().is_empty()).then_some(meta.title);

                    if sync_title.is_some() || meta.latest_activity_at_ms.is_some() {
                        this.store.update(cx, |s, cx| {
                            if let Some(title) = sync_title {
                                s.sync_chat_title(&attach_chat_id, title, cx);
                            }
                            if let Some(ts) = meta.latest_activity_at_ms {
                                s.sync_chat_updated_at(&attach_chat_id, ts, cx);
                            }
                        });
                    }
                }
                StreamAttachmentEvent::AttachError(err) => {
                    emit_err_toast(&this.overlays, ToastMessage::LoadChatFailed, err, cx);
                }
                StreamAttachmentEvent::Updated => {}
            },
            cx,
        );

        self.cached_views.insert(
            chat_id,
            CachedChatEntry {
                pane,
                _pane_sub: pane_sub,
                stream,
            },
        );
    }

    fn spawn_outline_load(
        &self,
        bridge: AppRuntime,
        chat_id: ChatId,
        pane_weak: WeakEntity<ChatView>,
        cx: &mut Context<Self>,
    ) {
        let outline_fut = bridge.outline(&chat_id, cx);

        cx.spawn(async move |_, cx| {
            if let Ok(outline) = outline_fut.await {
                let _ = pane_weak.update(cx, |p, cx| p.set_outline_entries(outline.entries, cx));
            }
        })
        .detach();
    }

    fn render_chat_stage(
        &self,
        chat_view: Option<Entity<ChatView>>,
        banner: Option<AnyElement>,
        terminal_drawer_window: Option<&Window>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let mut chat_column = v_flex().flex_1().min_h_0().w_full().overflow_hidden();

        if let Some(banner) = banner {
            chat_column = chat_column.child(banner);
        }

        if let Some(pane) = chat_view {
            chat_column = chat_column.child(
                self.chat_host
                    .render_stage(pane, Some(self.minimap.clone())),
            );

            if self.running_items_tray.read(cx).has_items() {
                chat_column = chat_column.child(self.running_items_tray.clone());
            }
        } else {
            chat_column = chat_column.child(div().flex_1().min_h_0());
        }

        chat_column = chat_column
            .child(PaneSlot::height(
                self.composer.clone(),
                self.composer_height,
            ))
            .child(PaneSlot::height(
                self.status_bar.clone(),
                px(STATUS_BAR_SLOT_HEIGHT),
            ));

        let mut shell = v_flex()
            .flex_min_w_0()
            .h_full()
            .overflow_hidden()
            .child(chat_column);

        if let Some(window) = terminal_drawer_window {
            let max_h = (f32::from(window.bounds().size.height) * 0.70)
                .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, 900.0);
            let drawer_h = (self.last_slice.terminal_drawer_height as f32)
                .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, max_h);

            let (store_live, store_end, drawer_pane) = (
                self.store.clone(),
                self.store.clone(),
                self.terminal_drawer_pane.clone(),
            );

            shell = shell.child(
                CollapsiblePane::new("workspace-terminal-drawer", PaneEdge::Bottom)
                    .open(self.terminal_drawer_open)
                    .size(px(drawer_h))
                    .animate(self.animate_terminal_drawer)
                    .debug_selector("terminal-drawer-animated-wrapper")
                    .resizable(
                        ResizableSplit::vertical(
                            "terminal-drawer-split",
                            drawer_h,
                            MIN_TERMINAL_DRAWER_HEIGHT as f32,
                            max_h,
                            DEFAULT_TERMINAL_DRAWER_HEIGHT as f32,
                        )
                        .on_resize(move |h, _, cx| {
                            store_live.update(cx, |s, cx| {
                                s.set_terminal_drawer_height_live(h.round() as u32, cx);
                            });
                        })
                        .on_resize_end(move |h, _, cx| {
                            store_end.update(cx, |s, cx| {
                                s.set_terminal_drawer_height(h.round() as u32, cx);
                            });
                        }),
                    )
                    // TerminalDrawerPane owns internal PaneSlots, so mount via uncached `.child`
                    // to keep PaneSlot boundaries flat (non-nested).
                    .child(move |_| drawer_pane.into_any_element()),
            );
        }

        shell
    }

    fn render_active_chat(
        &self,
        chat: &ChatSummary,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chat_view = self.cached_views.get(&chat.chat_id).map(|e| e.pane.clone());

        let banner = if self.last_slice.monitor_external_session_changes
            && let Some(sync) = self.last_slice.active_chat_external_sync.as_ref()
            && sync.chat_id == chat.chat_id
            && sync.status == ExternalChatSyncState::Modified
        {
            let reloading = self
                .chat_states
                .get(&sync.chat_id)
                .is_some_and(|s| s.reloading_external);
            let entity = cx.entity();
            let entity_reload = entity.clone();

            let source_display_name = sync
                .source
                .and_then(|ty| {
                    self.store
                        .read(cx)
                        .runtime()
                        .harnesses()
                        .get(ty)
                        .map(|h| h.descriptor().display_name)
                })
                .unwrap_or("External CLI");

            Some(
                render_external_sync_banner(
                    sync,
                    source_display_name,
                    reloading,
                    ExternalSyncBannerHandlers {
                        on_dismiss: Rc::new(move |id, _, cx| {
                            entity.update(cx, |this, cx| this.dismiss_external_sync(id, cx));
                        }),
                        on_reload: Rc::new(move |id, _, cx| {
                            entity_reload.update(cx, |this, cx| this.reload_external_chat(id, cx));
                        }),
                    },
                    cx,
                )
                .into_any_element(),
            )
        } else {
            None
        };

        self.render_chat_stage(chat_view, banner, Some(window), cx)
    }

    fn update_running_items_tray(
        &mut self,
        f: impl FnOnce(&mut RunningItemsTrayView, &mut Context<RunningItemsTrayView>),
        cx: &mut Context<Self>,
    ) {
        let was_visible = self.running_items_tray.read(cx).has_items();
        self.running_items_tray.update(cx, f);

        if was_visible != self.running_items_tray.read(cx).has_items() {
            cx.notify();
        }
    }

    pub(super) fn clear_running_items_tray(&mut self, cx: &mut Context<Self>) {
        self.update_running_items_tray(|tray, cx| tray.clear(cx), cx);
    }

    pub(super) fn sync_running_items_tray(
        &mut self,
        chat_id: &ChatId,
        slots: &ViewSlots,
        subagents_docked: bool,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) {
        self.update_running_items_tray(
            |tray, cx| tray.sync_from_slots(chat_id, slots, subagents_docked, chat_width, cx),
            cx,
        );
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_remote = self.is_remote_mode();

        let (show_right, right_maximized) = if is_remote {
            (
                self.active_remote_bot.is_some() && self.remote_bot_panel_open,
                self.remote_bot_panel_maximized,
            )
        } else {
            (
                self.right_panel.open && self.last_slice.active_terminal.is_none(),
                self.right_panel.maximized,
            )
        };

        let outer = div()
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .pr(px(INSET_MARGIN))
            .bg(cx.theme().bg_frame);

        if show_right && right_maximized {
            return outer
                .child(PaneSlot::fill(self.right_sidebar.clone()))
                .children(
                    self.subagent_sheet
                        .current()
                        .map(|((_, s, _), _)| s.clone()),
                )
                .children(
                    self.background_task_sheet
                        .as_ref()
                        .map(|(_, s, _)| s.clone()),
                )
                .child(self.trust_modal.clone());
        }

        let body = if let Some(remote_host_id) = &self.active_remote_host {
            if let Some((host_id, chat_id)) = &self.active_remote_chat {
                let key = (host_id.clone(), chat_id.clone());
                let chat_view = self.remote_cached_views.get(&key).map(|e| e.pane.clone());
                let banner = self.render_remote_status_banner(host_id, chat_id, cx);

                self.render_chat_stage(chat_view, banner, None, cx)
                    .into_any_element()
            } else {
                self.render_remote_empty_state(remote_host_id, cx)
                    .into_any_element()
            }
        } else {
            match (
                &self.last_slice.active_terminal,
                &self.last_slice.active_chat,
            ) {
                (Some(term), _) if term.hibernated => self
                    .render_hibernated_terminal(term, self.last_slice.active_workspace.as_ref(), cx)
                    .into_any_element(),
                (Some(term), _) => self.render_active_terminal(term, cx).into_any_element(),
                (None, None) => self.render_welcome(cx).into_any_element(),
                (None, Some(chat)) if chat.hibernated => self
                    .render_hibernated(chat, self.last_slice.active_workspace.as_ref(), cx)
                    .into_any_element(),
                (None, Some(chat)) => self.render_active_chat(chat, window, cx).into_any_element(),
            }
        };

        let canvas_body = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(body)
            .children(
                self.subagent_sheet
                    .current()
                    .map(|((_, s, _), _)| s.clone()),
            )
            .children(
                self.background_task_sheet
                    .as_ref()
                    .map(|(_, s, _)| s.clone()),
            );

        let main_column = v_flex()
            .flex_min_w_0()
            .h_full()
            .overflow_hidden()
            .child(PaneSlot::height(self.topbar.clone(), px(TITLEBAR_HEIGHT)))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pb(px(INSET_MARGIN))
                    .child(InsetCanvas::new().child(canvas_body)),
            );

        let (sidebar_open, sidebar_width) = {
            let s = self.store.read(cx);
            (s.sidebar_open(), s.sidebar_width())
        };

        let ws_w = (f32::from(window.bounds().size.width)
            - sidebar_occupied_width_px(sidebar_open, sidebar_width))
        .max(0.0);
        let bounds = resolve_right_panel_split_bounds(ws_w, INSET_MARGIN, INSET_MARGIN);
        let right_w = self.right_panel.sizing.resolve_width(bounds);
        let (avail, default_w) = (bounds.split_available, bounds.default_width);
        let (store_live, store_commit) = (self.store.clone(), self.store.clone());

        let right_slot = CollapsiblePane::new("workspace-right-sidebar", PaneEdge::Right)
            .open(show_right)
            .size(px(right_w))
            .animate(self.right_panel.animate)
            .debug_selector("right-sidebar-animated-wrapper")
            .resizable(
                ResizableSplit::horizontal(
                    "right-sidebar-split",
                    right_w,
                    bounds.min_width,
                    bounds.max_width,
                    default_w,
                )
                .with_thickness(px(INSET_MARGIN))
                .on_resize(move |w, _, cx| {
                    if let Some(ratio) = right_panel_width_to_ratio(w, avail, default_w) {
                        store_live.update(cx, |s, cx| s.set_right_panel_ratio_live(ratio, cx));
                    }
                })
                .on_resize_end(move |w, _, cx| {
                    if let Some(ratio) = right_panel_width_to_ratio(w, avail, default_w) {
                        store_commit.update(cx, |s, cx| {
                            s.commit_right_panel_ratio(ratio, Some(w), cx);
                        });
                    }
                }),
            )
            .pane(self.right_sidebar.clone());

        outer
            .child(main_column)
            .child(right_slot)
            .child(self.trust_modal.clone())
    }
}

/// Returns `true` when `prev` and `next` differ only in non-structural fields
/// (chat `updated_at_ms` / `activity`, non-hibernated terminal OSC metadata, or
/// preference fields already propagated directly to hosted views).
fn active_content_non_structural_only(
    prev: &ActiveContentSlice,
    next: &ActiveContentSlice,
) -> bool {
    let mut normalized = next.clone();
    normalized.auto_load_external_images = prev.auto_load_external_images;
    normalized.terminal_prefs_revision = prev.terminal_prefs_revision;

    if let (Some(prev_chat), Some(next_chat)) = (&prev.active_chat, normalized.active_chat.as_mut())
        && prev_chat.chat_id == next_chat.chat_id
    {
        next_chat.updated_at_ms = prev_chat.updated_at_ms;
        next_chat.last_activity_at_ms = prev_chat.last_activity_at_ms;
        next_chat.activity = prev_chat.activity.clone();
        next_chat.persisted = prev_chat.persisted;
    }

    let normalize_term = |prev_term: &Option<TerminalSummary>,
                          next_term: &mut Option<TerminalSummary>| {
        if let (Some(p), Some(n)) = (prev_term, next_term.as_mut())
            && p.id == n.id
            && !p.hibernated
            && !n.hibernated
        {
            n.title = p.title.clone();
            n.cwd = p.cwd.clone();
            n.busy = p.busy;
            n.cols = p.cols;
            n.rows = p.rows;
            n.updated_at_ms = p.updated_at_ms;
        }
    };
    normalize_term(&prev.active_terminal, &mut normalized.active_terminal);
    normalize_term(&prev.active_chat_drawer, &mut normalized.active_chat_drawer);

    prev == &normalized
}

fn right_panel_width_to_ratio(width: f32, split_available: f32, default_width: f32) -> Option<f32> {
    (split_available > 0.0).then(|| {
        if (width - default_width).abs() < 0.75 {
            RIGHT_PANEL_DEFAULT_RATIO
        } else {
            width / split_available
        }
    })
}

fn slice_drawer_open(slice: &ActiveContentSlice) -> bool {
    slice.active_chat.as_ref().is_some_and(|c| !c.hibernated)
        && slice
            .active_chat_drawer
            .as_ref()
            .is_some_and(|d| d.is_drawer_open() && !d.hibernated)
}
