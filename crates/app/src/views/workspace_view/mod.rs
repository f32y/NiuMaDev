//! Primary workspace surface inside the inset canvas: renders `WelcomeEmptyView`,
//! `HibernatedChatView`, or the active chat layout (`ChatView` + `ComposerView` + `StatusBar`)
//! mounted as flat parallel `PaneSlot` islands.

pub(crate) mod chat_session_host;
pub(crate) mod trust_modal_host;

mod chat_activity;
mod empty_states;
mod events;
mod external_sync;
mod prompt_pipeline;
mod sheets;
mod terminals;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task,
    WeakEntity, Window, div, px,
};
use nmd_app_core::{
    CancelTurnTarget, LifecycleEffect, RightSidebarFocusAction, ToastMessage,
    plan_cancel_turn_target,
};
use nmd_base::id::{ChatId, ProviderId, SubagentId, TerminalId, WorkspaceId};
use nmd_chat::provider_ops::{
    apply_pending_option_overlay, apply_provider_model_curation_with_ops,
    build_prestart_config_options_with_ops,
};
use nmd_chat_core::{PrependOutcome, PrependRejectReason, TranscriptStreamKey};
use nmd_chat_ui::{
    BackgroundTaskSheet, ChatTranscriptHost, ChatView, ExternalSyncBannerHandlers, ForkBannerInfo,
    MinimapView, RunningItemsTrayEvent, RunningItemsTrayView, release_owner_html_previews,
    render_external_sync_banner,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatPhase, RewoundPromptDraft, SlashCommand, ViewSlots};
use nmd_protocol::state::ChatWidthPreference;
use nmd_protocol::terminal::{DEFAULT_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT};
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_protocol::workspace::ExternalChatSyncState;
use nmd_storage::preferences::StatusBarItemId;
use nmd_storage::provider::ProviderConfig;
#[cfg(test)]
use nmd_terminal::{TerminalEventReceiver, TerminalSession};
#[cfg(test)]
use nmd_terminal_ui::{TerminalPane, WakeReceiver, WakeSignal};
use nmd_ui::{
    ActiveTheme, AnimatedPresence, CollapsiblePane, InsetCanvas, PaneEdge, PaneSlot,
    ResizableSplit, StyledExt, Theme, v_flex,
};
use tracing::warn;

use self::chat_session_host::{WindowRuntimeMirror, resolve_chat_provider};
use self::prompt_pipeline::AuthRequiredOverride;
use self::terminals::HostedTerminal;
use self::trust_modal_host::WorkspaceTrustModalHost;
use crate::app_runtime::AppRuntime;
use crate::app_state::{
    ActiveContentSlice, ActiveSurface, AppState, ChatSummary, RIGHT_PANEL_DEFAULT_RATIO,
    RightPanelSizing, SideChatEntry, TerminalSummary, WindowRuntimeState,
    resolve_right_panel_split_bounds,
};
use crate::memory_diagnostics::WorkspaceUiMemorySnapshot;
use crate::shortcuts::is_escape_bound_to_stop_generation;
use crate::views::app_actions::{
    AppActions, PendingTrustCheck, cancel_turn, emit_err_toast, spawn_workspace_trust_prep,
};
use crate::views::chat_stream::{
    ChatStreamAttachment, StreamAttachmentEvent, extract_chat_selection_with_window,
    prepend_history_page, spawn_chat_view,
};
use crate::views::composer_view::{ComposerSessionState, ComposerView};
use crate::views::right_sidebar::{ParentChatContext, RightSidebarEvent, RightSidebarPane};
use crate::views::settings_helpers::OverlayToastExt;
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
    hosted_terminals: HashMap<TerminalId, HostedTerminal>,
    pending_terminal_pastes: HashMap<TerminalId, String>,
    revs: WorkspaceRevisions,
    active_terminal_id: Option<TerminalId>,
    chat_states: HashMap<ChatId, ChatWorkspaceState>,
    next_trust_check_gen: u64,
    last_external_sync_check_at: Option<Instant>,
    workspace_commands_cache: RefCell<HashMap<(ProviderId, WorkspaceId), Vec<SlashCommand>>>,
    active_chat_id: Option<ChatId>,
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

        let right_sidebar = cx.new(|cx| {
            RightSidebarPane::new(store.clone(), overlays.clone(), weak_workspace, window, cx)
        });

        let initial_chat_width = last_slice.chat_width;
        let running_items_tray = cx.new(|_| RunningItemsTrayView::new(initial_chat_width));
        let overlays_for_trust = overlays.clone();
        let trust_modal = cx.new(|_| WorkspaceTrustModalHost::new(overlays_for_trust));
        let composer_height = composer.read(cx).desired_height(cx);

        let _subscriptions = vec![
            cx.observe(&store, |this, store, cx| {
                this.handle_store_update(store, cx)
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
                    let store = this.store.clone();
                    let overlays = this.overlays.clone();
                    let workspace = cx.entity();

                    AppActions::with_workspace(&store, &overlays, &workspace).execute_lifecycle(
                        LifecycleEffect::DeleteSideChat {
                            parent_chat_id: parent_chat_id.clone(),
                            side_chat_id: side_chat_id.clone(),
                        },
                        None,
                        cx,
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
            hosted_terminals: HashMap::new(),
            pending_terminal_pastes: HashMap::new(),
            revs,
            active_terminal_id: None,
            chat_states: HashMap::new(),
            next_trust_check_gen: 0,
            last_external_sync_check_at: None,
            workspace_commands_cache: RefCell::new(HashMap::new()),
            active_chat_id: None,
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
                self.sync_active_chat(entered_workspace, cx);
                self.sync_active_terminals(cx);
                synced_chat = true;

                if monitoring_enabled_now {
                    self.check_external_sync_in_background(true, cx);
                }

                cx.notify();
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

    pub fn refresh_active_git_branch(&mut self, cx: &mut Context<Self>) {
        if let Some(chat) = self.last_slice.active_chat.clone()
            && !chat.hibernated
        {
            self.fetch_git_branch(chat.cwd, cx);
        }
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
        let panes: Vec<_> = self.cached_views.values().map(|e| e.pane.clone()).collect();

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

    fn should_poll_git_branch(&self, cx: &App) -> bool {
        if !self.window_runtime.window_visible || !self.window_active {
            return false;
        }
        let Some(chat) = self
            .last_slice
            .active_chat
            .as_ref()
            .filter(|c| !c.hibernated)
        else {
            return false;
        };

        let show_git = self
            .store
            .read(cx)
            .status_bar_prefs_slice()
            .items
            .iter()
            .any(|i| i.id == StatusBarItemId::GitBranch && i.visible);

        if !show_git {
            return false;
        }

        let phase = self
            .cached_views
            .get(&chat.chat_id)
            .map_or(chat.phase, |e| e.pane.read(cx).slots().phase);

        phase.is_active_turn()
    }

    fn sync_git_branch_polling(&mut self, cx: &mut Context<Self>) {
        if !self.should_poll_git_branch(cx) {
            self.git_poll_task = None;
            return;
        }
        if self.git_poll_task.is_some() {
            return;
        }

        self.git_poll_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(BUSY_GIT_BRANCH_POLL_INTERVAL)
                    .await;

                let keep = this
                    .update(cx, |this, cx| {
                        if !this.should_poll_git_branch(cx) {
                            this.git_poll_task = None;
                            return false;
                        }
                        this.refresh_active_git_branch(cx);
                        true
                    })
                    .unwrap_or(false);

                if !keep {
                    break;
                }
            }
        }));
    }

    fn propagate_auto_load_external_images(&self, cx: &mut Context<Self>) {
        let enabled = self.last_slice.auto_load_external_images;
        let panes: Vec<_> = self.cached_views.values().map(|e| e.pane.clone()).collect();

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
        self.active_chat_id
            .as_ref()
            .and_then(|id| self.cached_views.get(id))
            .map(|e| e.pane.clone())
    }

    pub(super) fn cached_pane_weak(&self, chat_id: &ChatId) -> Option<WeakEntity<ChatView>> {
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

    pub(super) fn spawn_create_side_chat(
        &self,
        parent_chat_id: ChatId,
        window_handle: AnyWindowHandle,
        on_ok: impl FnOnce(&mut Self, SideChatEntry, &mut Window, &mut Context<Self>) + 'static,
        on_err: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let workspace = cx.entity();
        let this_ok = cx.weak_entity();
        let this_err = cx.weak_entity();

        AppActions::with_workspace(&store, &overlays, &workspace).spawn_create_side_chat(
            parent_chat_id,
            window_handle,
            move |entry, window, cx| {
                let _ = this_ok.update(cx, |this, cx| on_ok(this, entry, window, cx));
            },
            move |async_cx| {
                let _ = this_err.update(async_cx, |this, cx| on_err(this, cx));
            },
            cx,
        );
    }

    pub fn composer_focus_handle(&self, cx: &App) -> FocusHandle {
        self.composer.read(cx).input_focus_handle(cx)
    }

    /// Opens and focuses the in-conversation `FindBar` on the foreground `ChatView`
    /// (`SubagentSheet` when open, otherwise the active main `ChatView`).
    pub fn open_active_chat_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }
        if self.right_panel.open
            && self.right_panel.maximized
            && self.last_slice.active_terminal.is_none()
        {
            self.right_sidebar
                .update(cx, |p, cx| _ = p.open_active_side_find(window, cx));
            return;
        }
        if let Some((_, sheet, _)) = self.active_subagent_sheet() {
            sheet.clone().update(cx, |s, cx| s.open_find(window, cx));
            return;
        }
        if let Some(pane) = self.active_chat_pane() {
            pane.update(cx, |p, cx| p.open_find(window, cx));
        }
    }

    /// Focuses the composer input, or quotes the current message selection into it if non-empty.
    pub fn focus_or_quote_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        self.unmaximize_right_panel(&chat_id, cx);

        if let Some(pane) = self.active_chat_pane()
            && extract_chat_selection_with_window(
                self,
                &pane,
                false,
                window,
                cx,
                |this, selected, mut window, cx| {
                    let quoted = this.composer.update(cx, |c, cx| {
                        c.insert_quote(selected.as_ref(), window.as_deref_mut(), cx)
                    });

                    if quoted {
                        let msg = tr!(cx, "chat.quoted_to_input");
                        this.overlays.toast_ok(msg, None, cx);
                    } else if let Some(window) = window {
                        window.focus(&this.composer_focus_handle(cx), cx);
                    }
                },
            )
        {
            return;
        }

        window.focus(&self.composer_focus_handle(cx), cx);
    }

    pub(crate) fn right_sidebar_and_drawer_focus(&self, window: &Window, cx: &App) -> (bool, bool) {
        let focus_in_right = self.right_sidebar.read(cx).contains_focused(window, cx);

        let focus_in_drawer = self.terminal_drawer_open
            && self
                .last_slice
                .active_chat_drawer
                .as_ref()
                .and_then(|d| self.hosted_terminals.get(&d.id))
                .is_some_and(|h| {
                    h.pane
                        .read(cx)
                        .focus_handle(cx)
                        .contains_focused(window, cx)
                });

        (focus_in_right, focus_in_drawer)
    }

    pub(crate) fn apply_right_sidebar_focus(
        &mut self,
        focus: RightSidebarFocusAction,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match focus {
            RightSidebarFocusAction::None | RightSidebarFocusAction::PreserveDrawerFocus => {}
            RightSidebarFocusAction::FocusSideInput => {
                if let Some(window) = window {
                    self.right_sidebar
                        .update(cx, |p, cx| _ = p.focus_active_side_input(window, cx));
                } else {
                    let sidebar = self.right_sidebar.downgrade();
                    let window_handle = self.window_handle;

                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_, window, cx| {
                            let _ = sidebar.update(cx, |p, cx| {
                                _ = p.focus_active_side_input(window, cx);
                            });
                        });
                    });
                }
            }
            RightSidebarFocusAction::FocusComposer {
                allow_when_find_open,
            } => {
                if self.should_focus_composer(allow_when_find_open, cx) {
                    if let Some(window) = window {
                        window.focus(&self.composer_focus_handle(cx), cx);
                    } else {
                        self.schedule_focus_composer_inner(allow_when_find_open, cx);
                    }
                }
            }
        }
    }

    pub(crate) fn cleanup_deleted_side_chat(
        &mut self,
        side_chat_id: &ChatId,
        cx: &mut Context<Self>,
    ) {
        self.chat_states.remove(side_chat_id);

        if self
            .subagent_sheet
            .current()
            .is_some_and(|((id, _, _), _)| id == side_chat_id)
        {
            self.subagent_sheet.close_immediately(cx);
        }

        if self
            .background_task_sheet
            .as_ref()
            .is_some_and(|(id, _, _)| id == side_chat_id)
        {
            self.background_task_sheet = None;
            cx.notify();
        }

        self.right_sidebar.update(cx, |p, cx| {
            p.cleanup_deleted_side_chat(side_chat_id, cx);
        });
    }

    pub(crate) fn finish_reset_chat(
        &mut self,
        chat_id: &ChatId,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.cached_views.remove(chat_id);
        self.chat_states.remove(chat_id);

        if self
            .subagent_sheet
            .current()
            .is_some_and(|((id, _, _), _)| id == chat_id)
        {
            self.subagent_sheet.close_immediately(cx);
        }

        if self
            .background_task_sheet
            .as_ref()
            .is_some_and(|(id, _, _)| id == chat_id)
        {
            self.background_task_sheet = None;
        }

        if let Some(window) = window {
            self.clear_draft_and_focus_composer(window, cx);
        } else {
            self.schedule_focus_composer_on_interaction(cx);
        }
    }

    /// Toggles the per-chat auxiliary right sidebar and synchronizes keyboard focus.
    pub fn toggle_right_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_active_chat_surface() {
            return;
        }
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let workspace = cx.entity();

        AppActions::with_workspace(&store, &overlays, &workspace).request_toggle_right_sidebar(
            chat_id,
            Some(window),
            cx,
        );
    }

    /// Expands the auxiliary right sidebar and either quotes the current transcript selection
    /// into a side chat or focuses the side chat input (creating a new side tab if none is open).
    pub fn focus_or_quote_side_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.has_active_chat_surface() || self.active_chat_id.is_none() {
            return;
        }

        let selection_source = match self.active_subagent_sheet() {
            Some((_, sheet, _)) => Some((sheet.read(cx).chat_view().clone(), true)),
            None => self.active_chat_pane().map(|pane| (pane, false)),
        };

        if let Some((pane, from_sheet)) = selection_source
            && extract_chat_selection_with_window(
                self,
                &pane,
                true,
                window,
                cx,
                move |this, selected, window, cx| {
                    if from_sheet {
                        this.close_subagent_sheet(true, false, cx);
                    }
                    this.open_side_chat_with_optional_quote(Some(selected.to_string()), window, cx);
                },
            )
        {
            return;
        }

        self.open_side_chat_with_optional_quote(None, Some(window), cx);
    }

    pub(super) fn open_side_chat_with_optional_quote(
        &mut self,
        quote: Option<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if !self.has_active_chat_surface() {
            return;
        }
        let Some(parent_chat_id) = self.active_chat_id.clone() else {
            return;
        };

        let normalized_quote = quote.filter(|text| !text.trim().is_empty());

        let active_side_id = self
            .store
            .read(cx)
            .right_panel_state(&parent_chat_id)
            .active_side_chat_id()
            .cloned();

        if let Some(side_id) = active_side_id {
            self.store.update(cx, |s, cx| {
                s.set_right_panel_open(&parent_chat_id, true, cx)
            });

            if self.right_sidebar.update(cx, |p, cx| {
                p.queue_quote_or_focus_for_side_chat(side_id, normalized_quote, window, cx)
            }) {
                let msg = tr!(cx, "side_chat.quoted_to_input");
                self.overlays.toast_ok(msg, None, cx);
            }

            return;
        }

        if let Some(pending) = self.pending_side_chat_creates.get_mut(&parent_chat_id) {
            if let Some(text) = normalized_quote {
                pending.push(text);
            }
            return;
        }

        self.pending_side_chat_creates.insert(
            parent_chat_id.clone(),
            normalized_quote.into_iter().collect(),
        );
        let (ok_parent, err_parent) = (parent_chat_id.clone(), parent_chat_id.clone());

        self.spawn_create_side_chat(
            parent_chat_id,
            self.window_handle,
            move |this, entry, window, cx| {
                let quotes = this
                    .pending_side_chat_creates
                    .remove(&ok_parent)
                    .unwrap_or_default();

                if this.active_chat_id.as_ref() != Some(&ok_parent)
                    || !this.has_active_chat_surface()
                {
                    return;
                }

                let mut quoted_any = false;

                let items: Vec<Option<String>> = if quotes.is_empty() {
                    vec![None]
                } else {
                    quotes.into_iter().map(Some).collect()
                };

                for text in items {
                    let has_quote = text.is_some();

                    let quoted = this.right_sidebar.update(cx, |p, cx| {
                        p.queue_quote_or_focus_for_side_chat(
                            entry.chat_id.clone(),
                            text,
                            Some(window),
                            cx,
                        )
                    });
                    quoted_any |= has_quote && quoted;
                }

                if quoted_any {
                    let msg = tr!(cx, "side_chat.quoted_to_input");
                    this.overlays.toast_ok(msg, None, cx);
                }
            },
            move |this, _| {
                this.pending_side_chat_creates.remove(&err_parent);
            },
            cx,
        );
    }

    /// Toggles the composer model/options picker popover when available for the active chat.
    pub fn toggle_active_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }
        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        self.unmaximize_right_panel(&chat_id, cx);
        self.composer
            .update(cx, |c, cx| _ = c.toggle_model_picker(window, cx));
    }

    /// Cancels the active side or main chat turn (or pending trust check) when running.
    pub fn cancel_active_turn_if_running(
        &mut self,
        window: Option<&Window>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return false;
        }

        let focus_in_right =
            window.is_some_and(|win| self.right_sidebar.read(cx).contains_focused(win, cx));
        let active_side_id = self.right_sidebar.read(cx).active_side_chat_id().cloned();
        let active_side_can_cancel = self.right_sidebar.read(cx).active_side_chat_can_cancel(cx);

        let main_can_cancel =
            self.active_chat_id.as_ref().is_some_and(|chat_id| {
                self.chat_states
                    .get(chat_id)
                    .is_some_and(|s| s.pending_trust_check.is_some())
                    || self.composer.read(cx).is_running()
                    || self.last_slice.active_chat.as_ref().is_some_and(|c| {
                        &c.chat_id == chat_id && !c.hibernated && c.phase.can_cancel()
                    })
            });

        let Some(target) = plan_cancel_turn_target(
            self.right_panel.open,
            self.right_panel.maximized,
            focus_in_right,
            active_side_id.as_ref(),
            active_side_can_cancel,
            self.active_chat_id.as_ref(),
            main_can_cancel,
        ) else {
            return false;
        };

        match target {
            CancelTurnTarget::SideChat(side_id) => self
                .right_sidebar
                .update(cx, |p, cx| p.stop_side_chat(&side_id, cx)),
            CancelTurnTarget::MainChat(chat_id) => {
                if !self.cancel_pending_trust_check(&chat_id, cx) {
                    cancel_turn(&self.store, &self.overlays, chat_id, cx);
                }
                true
            }
        }
    }

    pub(crate) fn handle_global_escape_stop(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return false;
        }
        if let Some(pane) = self.active_chat_pane()
            && pane.read(cx).is_find_open()
        {
            pane.update(cx, |p, cx| p.close_find(cx));
            return true;
        }
        if self
            .composer
            .update(cx, |c, cx| c.dismiss_transient_ui(Some(window), cx))
        {
            return true;
        }

        is_escape_bound_to_stop_generation(cx)
            && self.cancel_active_turn_if_running(Some(window), cx)
    }

    fn should_focus_composer(&self, allow_when_find_open: bool, cx: &App) -> bool {
        let blocked_by_find = !allow_when_find_open
            && self
                .active_chat_pane()
                .is_some_and(|pane| pane.read(cx).is_find_open());

        self.has_active_chat_surface()
            && self.active_chat_id.is_some()
            && !self.right_panel.maximized
            && !blocked_by_find
            && self.active_subagent_sheet().is_none()
            && !self.trust_modal_open
            && !self.overlays.read(cx).has_blocking_modal()
    }

    pub(crate) fn focus_active_side_input_if_maximized(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.right_panel.open || !self.right_panel.maximized || !self.has_active_chat_surface()
        {
            return false;
        }
        self.right_sidebar
            .update(cx, |p, cx| p.focus_active_side_input(window, cx))
    }

    pub(crate) fn can_focus_composer_on_interaction(&self, cx: &App) -> bool {
        self.should_focus_composer(true, cx)
    }

    fn schedule_focus_composer(&self, cx: &mut Context<Self>) {
        self.schedule_focus_composer_inner(false, cx);
    }

    pub(crate) fn schedule_focus_composer_on_interaction(&self, cx: &mut Context<Self>) {
        self.schedule_focus_composer_inner(true, cx);
    }

    fn schedule_focus_composer_inner(&self, allow_when_find_open: bool, cx: &mut Context<Self>) {
        self.defer_focus_when(
            move |view, cx| {
                view.should_focus_composer(allow_when_find_open, cx)
                    .then(|| view.composer.read(cx).input_focus_handle(cx))
            },
            |_, _| true,
            cx,
        );
    }

    pub(crate) fn has_pending_trust_modal(&self) -> bool {
        self.trust_modal_open
    }

    pub(crate) fn handle_question_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let is_escape = event.keystroke.key == "escape";

        if let Some((_, sheet, _)) = self.active_subagent_sheet() {
            if is_escape && !sheet.clone().update(cx, |s, cx| s.close_find_if_open(cx)) {
                self.close_subagent_sheet(true, true, cx);
            }
            return is_escape;
        }
        if self.background_task_sheet.is_some() {
            if is_escape {
                self.background_task_sheet = None;
                cx.notify();
            }
            return is_escape;
        }
        if self.right_panel.open
            && is_escape
            && self
                .right_sidebar
                .update(cx, |p, cx| p.handle_escape_if_focused(window, cx))
        {
            return true;
        }

        self.composer
            .update(cx, |c, cx| c.handle_question_key_down(event, window, cx))
    }

    pub fn load_rewound_draft_for_chat(
        &mut self,
        chat_id: &ChatId,
        is_side_chat: bool,
        draft: &RewoundPromptDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_side_chat
            && self
                .right_sidebar
                .update(cx, |p, cx| p.load_rewound_draft(chat_id, draft, window, cx))
        {
            return;
        }

        self.composer
            .update(cx, |c, cx| c.load_rewound_draft(draft, window, cx));
        let handle = self.composer_focus_handle(cx);
        window.focus(&handle, cx);
    }

    #[cfg(test)]
    pub(crate) fn terminal_drawer_pane(&self) -> &Entity<TerminalDrawerPane> {
        &self.terminal_drawer_pane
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

    #[cfg(test)]
    pub(crate) fn trigger_external_sync_check_for_test(&mut self, cx: &mut Context<Self>) {
        self.check_external_sync_in_background(true, cx);
    }

    #[cfg(test)]
    pub(crate) fn minimap_view(&self) -> &Entity<MinimapView> {
        &self.minimap
    }

    pub(super) fn active_subagent_sheet(
        &self,
    ) -> Option<&(ChatId, Entity<SubagentSheet>, Subscription)> {
        self.subagent_sheet
            .current()
            .and_then(|(entry, open)| open.then_some(entry))
    }

    #[cfg(test)]
    pub(crate) fn subagent_sheet(&self) -> Option<&Entity<SubagentSheet>> {
        self.active_subagent_sheet().map(|(_, sheet, _)| sheet)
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

    fn warm_chat_in_background(&mut self, chat: &ChatSummary, cx: &mut Context<Self>) {
        let (bridge, provider) = resolve_chat_provider(&self.store, &chat.provider_id, cx);

        let Some(provider) = provider.filter(|_| !bridge.is_chat_live(&chat.chat_id)) else {
            return;
        };

        let (chat_id, ws_id, cwd) = (
            chat.chat_id.clone(),
            chat.workspace_id.clone(),
            chat.cwd.clone(),
        );

        if let Some(bg_task) = spawn_workspace_trust_prep(&self.store, &ws_id, &provider, cx) {
            cx.spawn(async move |this, cx| {
                if matches!(
                    bg_task.await,
                    WorkspaceTrustPrepareResult::NeedsApproval { .. }
                ) {
                    return;
                }

                let _ = this.update(cx, |this, cx| {
                    if this.is_chat_open_and_awake(&chat_id, cx)
                        && !this.store.read(cx).runtime().is_chat_live(&chat_id)
                    {
                        this.start_background_warm_chat(chat_id, ws_id, cwd, provider, cx);
                    }
                });
            })
            .detach();

            return;
        }

        self.start_background_warm_chat(chat_id, ws_id, cwd, provider, cx);
    }

    fn start_background_warm_chat(
        &mut self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        cwd: String,
        provider: ProviderConfig,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).runtime().clone();
        let this_weak = cx.weak_entity();
        let target_chat_id = chat_id.clone();

        bridge.warm_chat(
            chat_id,
            workspace_id,
            cwd,
            provider,
            cx,
            move |res, async_cx| {
                let _ = this_weak.update(async_cx, |this, cx| {
                    if !this.is_chat_open_and_awake(&target_chat_id, cx) {
                        return;
                    }

                    match res {
                        Ok(()) => {
                            this.sync_composer_if_active(&target_chat_id, cx);
                            this.check_external_sync_in_background(true, cx);
                        }
                        Err(err) if err.is_auth_required => {
                            this.set_auth_required(
                                &target_chat_id,
                                err.message,
                                None,
                                true,
                                false,
                                cx,
                            );
                        }
                        Err(err) => warn!(
                            chat_id = target_chat_id.as_str(),
                            error = err.message.as_str(),
                            "background harness warm-up after resume failed"
                        ),
                    }
                });
            },
        );
    }

    fn sync_composer_models_refreshing(&mut self, cx: &mut Context<Self>) {
        let refreshing = {
            let store = self.store.read(cx);
            self.last_slice.active_chat.as_ref().is_some_and(|chat| {
                store
                    .provider_by_id(&chat.provider_id)
                    .is_some_and(|p| store.is_provider_models_refreshing(&p.id, cx))
            })
        };

        self.composer
            .update(cx, |c, cx| c.set_models_refreshing(refreshing, cx));
    }

    fn build_composer_session_state(
        &self,
        chat: &ChatSummary,
        is_live: bool,
        slots: &ViewSlots,
        plan_docked: bool,
        cx: &App,
    ) -> ComposerSessionState {
        let mut state = ComposerSessionState::from_slots(
            self.last_slice.active_workspace.clone(),
            chat.provider_id.clone(),
            chat.provider_type,
            is_live,
            slots,
            plan_docked,
        )
        .with_chat_id(chat.chat_id.clone());

        let cache_key = (chat.provider_id.clone(), chat.workspace_id.clone());

        if !slots.commands.is_empty() {
            self.workspace_commands_cache
                .borrow_mut()
                .insert(cache_key, slots.commands.clone());
        } else if !is_live
            && let Some(cached) = self
                .workspace_commands_cache
                .borrow()
                .get(&cache_key)
                .cloned()
        {
            state.commands = cached;
        }

        let store = self.store.read(cx);
        let bridge = store.runtime();

        if let Some(provider) = store.provider_by_id(&chat.provider_id) {
            state.models_refreshing = store.is_provider_models_refreshing(&provider.id, cx);
            let discovered = store.provider_models(&provider.id);

            let mut effective = if let Some(harness) = bridge.harnesses().get(provider.ty()) {
                let config_ops = harness.config_ops();

                if !slots.config_options.is_empty() {
                    if is_live {
                        bridge.cache_provider_option_template(&provider.id, &slots.config_options);
                    }

                    apply_provider_model_curation_with_ops(
                        slots.config_options.clone(),
                        provider,
                        discovered,
                        config_ops,
                    )
                } else {
                    let template = bridge.provider_option_template(&provider.id);

                    build_prestart_config_options_with_ops(
                        provider,
                        discovered,
                        template.as_deref(),
                        chat.last_mode_id.as_deref(),
                        chat.last_model_id.as_deref(),
                        chat.last_thought_level.as_deref(),
                        config_ops,
                    )
                }
            } else {
                slots.config_options.clone()
            };

            if let Some(pending) = bridge.pending_chat_options(&chat.chat_id) {
                effective =
                    apply_pending_option_overlay(&effective, &pending, provider, discovered, |m| {
                        bridge
                            .chat_runtime_ref()
                            .thought_level_memory()
                            .lock()
                            .peek(&provider.id, m)
                    });
            }

            state.config_options = effective;
        }

        let chat_state = self.chat_states.get(&chat.chat_id);
        let is_reconnecting = chat_state.is_some_and(|s| s.reconnecting_auth);
        let auth_override = chat_state.and_then(|s| s.auth_override.as_ref());

        if is_reconnecting {
            state.phase = ChatPhase::AuthRequired;

            if state.last_error.is_none()
                && let Some(info) = auth_override
            {
                state.last_error = Some(info.error_message.clone());
            }
        } else if let Some(info) = auth_override
            && state.phase != ChatPhase::AuthRequired
        {
            state.phase = ChatPhase::AuthRequired;
            state.last_error = Some(info.error_message.clone());
        }

        state.auth_reconnecting = is_reconnecting;
        state.has_auth_retry_prompt = auth_override.is_some_and(|i| i.retry_prompt.is_some());

        state
    }

    pub(super) fn sync_composer_from_slots(
        &self,
        chat: &ChatSummary,
        is_live: bool,
        slots: &ViewSlots,
        plan_docked: bool,
        cx: &mut Context<Self>,
    ) {
        let next_state = self.build_composer_session_state(chat, is_live, slots, plan_docked, cx);
        self.composer
            .update(cx, |c, cx| c.sync_session(next_state, cx));
    }

    fn sync_composer_for_active_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };
        let Some(entry) = self.cached_views.get(&chat.chat_id) else {
            return;
        };

        let (slots, plan_docked) = {
            let p = entry.pane.read(cx);
            (p.slots().clone(), p.is_plan_docked())
        };

        let is_live = self.store.read(cx).runtime().is_chat_live(&chat.chat_id);
        self.sync_composer_from_slots(&chat, is_live, &slots, plan_docked, cx);
    }

    fn active_chat_effective_phase(&self, chat: &ChatSummary, cx: &App) -> ChatPhase {
        match self
            .cached_views
            .get(&chat.chat_id)
            .map(|e| e.pane.read(cx).slots().phase)
        {
            Some(p) if p.is_working() => p,
            _ if chat.phase.is_working() => chat.phase,
            Some(p) => p,
            None => chat.phase,
        }
    }

    fn prune_cached_views(&mut self, cx: &mut Context<Self>) {
        let mut evicted_owners = Vec::new();

        {
            let store = self.store.read(cx);
            let right_sidebar = self.right_sidebar.read(cx);
            let (bg_lru, chats) = (store.background_views(), store.chats());
            let is_awake = |id: &ChatId| chats.iter().any(|c| &c.chat_id == id && !c.hibernated);
            let is_live_side = |id: &ChatId| right_sidebar.has_live_side_chat(id);

            self.cached_views.retain(|id, entry| {
                let keep = is_awake(id) && bg_lru.contains(id);
                if !keep {
                    evicted_owners.push(entry.pane.entity_id());
                }
                keep
            });

            self.chat_states
                .retain(|id, _| is_awake(id) || is_live_side(id));

            if let Some(((sheet_id, _, _), _)) = self.subagent_sheet.current()
                && !is_awake(sheet_id)
                && !is_live_side(sheet_id)
            {
                self.subagent_sheet.close_immediately(cx);
            }
        }

        for owner_id in evicted_owners {
            release_owner_html_previews(owner_id, cx);
        }
    }

    fn update_chat_state(&mut self, chat_id: &ChatId, f: impl FnOnce(&mut ChatWorkspaceState)) {
        if let Some(state) = self.chat_states.get_mut(chat_id) {
            f(state);
            if state.is_empty() {
                self.chat_states.remove(chat_id);
            }
        }
    }

    fn chat_state_mut(&mut self, chat_id: &ChatId) -> &mut ChatWorkspaceState {
        self.chat_states.entry(chat_id.clone()).or_default()
    }

    fn prune_chat_state_if_empty(&mut self, chat_id: &ChatId) {
        self.update_chat_state(chat_id, |_| {});
    }

    fn prune_composer_drafts(&self, cx: &mut Context<Self>) {
        let composer_ref = self.composer.read(cx);

        if composer_ref.saved_draft_count() == 0 && composer_ref.cached_history_count() == 0 {
            return;
        }

        let open_ids: HashSet<ChatId> = self
            .store
            .read(cx)
            .chats()
            .iter()
            .map(|c| c.chat_id.clone())
            .collect();
        self.composer.update(cx, |c, _| c.retain_drafts(&open_ids));
    }

    fn resolve_fork_banner_info(&self, chat: &ChatSummary) -> Option<ForkBannerInfo> {
        Some(ForkBannerInfo {
            parent_chat_id: chat.parent_chat_id.clone()?,
            parent_title: self
                .last_slice
                .parent_chat_title
                .clone()
                .map(SharedString::from),
            parent_available: self.last_slice.parent_chat_available,
            forked_from_turn: chat.forked_from_turn,
            forked_from_item_id: chat.forked_from_item_id.clone(),
        })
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

    fn render_active_chat(
        &self,
        chat: &ChatSummary,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chat_view = self.cached_views.get(&chat.chat_id).map(|e| e.pane.clone());
        let mut chat_column = v_flex().flex_1().min_h_0().w_full().overflow_hidden();

        if self.last_slice.monitor_external_session_changes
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

            chat_column = chat_column.child(render_external_sync_banner(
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
            ));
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

        let max_h = (f32::from(window.bounds().size.height) * 0.70)
            .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, 900.0);
        let drawer_h = (self.last_slice.terminal_drawer_height as f32)
            .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, max_h);

        let (store_live, store_end, drawer_pane) = (
            self.store.clone(),
            self.store.clone(),
            self.terminal_drawer_pane.clone(),
        );

        v_flex()
            .flex_min_w_0()
            .h_full()
            .overflow_hidden()
            .child(chat_column)
            .child(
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
            )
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
        let show_right = self.right_panel.open && self.last_slice.active_terminal.is_none();

        let outer = div()
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .pr(px(INSET_MARGIN))
            .bg(cx.theme().bg_frame);

        if show_right && self.right_panel.maximized {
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

        let body = match (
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
