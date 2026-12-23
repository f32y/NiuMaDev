//! Primary workspace surface inside the inset canvas: renders `WelcomeEmptyView`,
//! `HibernatedChatView`, or the active chat layout (`ChatView` + `ComposerView` + `StatusBar`)
//! mounted as flat parallel `PaneSlot` islands.

mod chat_activity;
mod empty_states;
mod events;
mod prompt_pipeline;
mod sheets;
mod terminals;
mod trust_modal_host;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, Focusable, IntoElement,
    KeyDownEvent, ParentElement, Pixels, Render, SharedString, Styled, Subscription, Task, Window,
    div, px,
};
use nmd_base::id::{ChatId, ProviderId, SubagentId, TerminalId, WorkspaceId};
use nmd_chat::provider_ops::{
    apply_pending_option_overlay, apply_provider_model_curation, build_prestart_config_options,
};
use nmd_chat_ui::{
    BackgroundTaskSheet, ChatTranscriptHost, ChatView, ExternalSyncBannerHandlers, ForkBannerInfo,
    MinimapView, RunningItemsTrayEvent, RunningItemsTrayView, release_owner_html_previews,
    render_external_sync_banner,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{ChatPatch, ChatPhase, RewoundPromptDraft, SlashCommand, ViewSlots};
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
    ActiveTheme, CollapsiblePane, InsetCanvas, PaneEdge, PaneSlot, ResizableSplit, Theme,
};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tracing::warn;

use self::prompt_pipeline::{AuthRequiredOverride, PendingTrustCheck};
use self::terminals::HostedTerminal;
use self::trust_modal_host::WorkspaceTrustModalHost;
use super::composer_view::{ComposerSessionState, ComposerView};
use super::right_sidebar::{ParentChatContext, RightSidebarEvent, RightSidebarPane};
use super::settings_helpers::OverlayToastExt;
use super::status_bar::StatusBar;
use super::subagent_sheet::SubagentSheet;
use super::terminal_panes::TerminalDrawerPane;
#[cfg(test)]
use super::terminal_panes::{
    build_terminal_action_labels, build_terminal_config, build_terminal_theme,
};
use super::topbar_view::{TopbarView, sidebar_occupied_width_px};
use super::{INSET_MARGIN, ShellOverlayState, TerminalControlCommand};
use crate::app_runtime::{
    AppRuntime, AttachedChat, DEFAULT_HISTORY_TAIL_SIZE, RecoveredChatStream,
};
use crate::app_state::{
    ActiveContentSlice, ActiveSurface, AppState, ChatSummary, RIGHT_PANEL_DEFAULT_RATIO,
    RightPanelSizing, TerminalSummary, resolve_right_panel_split_bounds,
};
use crate::memory_diagnostics::WorkspaceUiMemorySnapshot;
use crate::shortcuts::is_escape_bound_to_stop_generation;
use crate::utils::local_path_to_native_path_buf;
use crate::window::TITLEBAR_HEIGHT;

const STATUS_BAR_SLOT_HEIGHT: f32 = 34.0;
const BUSY_GIT_BRANCH_POLL_INTERVAL: Duration = Duration::from_secs(6);
const EXTERNAL_SYNC_FOCUS_THROTTLE: Duration = Duration::from_secs(2);

struct CachedChatEntry {
    pane: Entity<ChatView>,
    attached_live: bool,
    _pane_sub: Subscription,
    _attach_task: Option<Task<()>>,
    _patch_task: Option<Task<()>>,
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
struct TerminalPendingState {
    spawn_error: Option<String>,
    pending_paste: Option<String>,
}

impl TerminalPendingState {
    fn is_empty(&self) -> bool {
        self.spawn_error.is_none() && self.pending_paste.is_none()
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
    right_panel_open: bool,
    right_panel_maximized: bool,
    right_panel_sizing: RightPanelSizing,
    animate_right_panel: bool,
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
    terminal_pending: HashMap<TerminalId, TerminalPendingState>,
    last_terminal_cmd_seq: u64,
    last_terminal_prefs_revision: u64,
    last_data_revision: u64,
    last_drawer_height_revision: u64,
    last_right_panel_revision: u64,
    last_right_panel_width_revision: u64,
    last_provider_models_refreshing_revision: u64,
    active_terminal_id: Option<TerminalId>,
    chat_states: HashMap<ChatId, ChatWorkspaceState>,
    next_trust_check_gen: u64,
    last_external_sync_check_at: Option<Instant>,
    workspace_commands_cache: RefCell<HashMap<(ProviderId, WorkspaceId), Vec<SlashCommand>>>,
    active_chat_id: Option<ChatId>,
    subagent_sheet: Option<(ChatId, Entity<SubagentSheet>, Subscription)>,
    background_task_sheet: Option<(ChatId, Entity<BackgroundTaskSheet>, Subscription)>,
    last_git_cwd: Option<String>,
    git_poll_task: Option<Task<()>>,
    window_handle: AnyWindowHandle,
    window_visible: bool,
    window_active: bool,
    display_refresh_interval: Option<Duration>,
    render_count: Cell<usize>,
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
        let (
            last_slice,
            last_data_revision,
            last_drawer_height_revision,
            last_right_panel_revision,
            last_right_panel_width_revision,
            last_provider_models_refreshing_revision,
            right_panel_sizing,
        ) = {
            let s = store.read(cx);

            (
                s.active_content_slice(),
                s.data_revision(),
                s.drawer_height_revision(),
                s.right_panel_revision(),
                s.right_panel_width_revision(),
                s.provider_models_refreshing_revision(),
                s.right_panel_sizing(),
            )
        };

        let terminal_drawer_open = slice_drawer_open(&last_slice);

        let (right_panel_open, right_panel_maximized) = last_slice
            .active_chat
            .as_ref()
            .filter(|chat| !chat.hibernated)
            .map(|chat| {
                let s = store.read(cx);

                (
                    s.is_right_panel_open(&chat.chat_id),
                    s.is_right_panel_maximized(&chat.chat_id),
                )
            })
            .unwrap_or((false, false));

        let last_terminal_prefs_revision = last_slice.terminal_prefs_revision;
        let window_handle = window.window_handle();
        let window_visible = window.is_visible();
        let window_active = window.is_window_active();
        let display_refresh_interval = window.refresh_interval(cx);
        let minimap = cx.new(MinimapView::new);
        let chat_host = ChatTranscriptHost::new(cx);
        let composer = cx.new(|cx| ComposerView::new(store.clone(), window, cx));
        let status_bar = cx.new(|cx| StatusBar::new(store.clone(), window_visible, cx));
        let terminal_drawer_pane = cx.new(TerminalDrawerPane::new);

        let right_sidebar =
            cx.new(|cx| RightSidebarPane::new(store.clone(), overlays.clone(), window, cx));

        let initial_chat_width = last_slice.chat_width;
        let running_items_tray = cx.new(|_cx| RunningItemsTrayView::new(initial_chat_width));
        let overlays_for_trust = overlays.clone();
        let trust_modal = cx.new(|_cx| WorkspaceTrustModalHost::new(overlays_for_trust));
        let composer_height = composer.read(cx).desired_height(cx);

        let store_sub = cx.observe(&store, |this, store, cx| {
            let (
                data_rev,
                drawer_rev,
                live_drawer_height,
                right_panel_rev,
                right_width_rev,
                models_refreshing_rev,
                live_right_sizing,
            ) = {
                let s = store.read(cx);

                (
                    s.data_revision(),
                    s.drawer_height_revision(),
                    s.terminal_drawer_height(),
                    s.right_panel_revision(),
                    s.right_panel_width_revision(),
                    s.provider_models_refreshing_revision(),
                    s.right_panel_sizing(),
                )
            };

            if data_rev == this.last_data_revision {
                let mut should_notify = false;

                if drawer_rev != this.last_drawer_height_revision {
                    this.last_drawer_height_revision = drawer_rev;

                    if this.last_slice.terminal_drawer_height != live_drawer_height {
                        this.last_slice.terminal_drawer_height = live_drawer_height;

                        if this.terminal_drawer_open {
                            this.animate_terminal_drawer = false;
                            should_notify = true;
                        }
                    }
                }

                if right_width_rev != this.last_right_panel_width_revision {
                    this.last_right_panel_width_revision = right_width_rev;

                    if !this.right_panel_sizing.approx_eq(live_right_sizing) {
                        this.right_panel_sizing = live_right_sizing;

                        if this.right_panel_open && !this.right_panel_maximized {
                            this.animate_right_panel = false;
                            should_notify = true;
                        }
                    }
                }

                if right_panel_rev != this.last_right_panel_revision {
                    this.last_right_panel_revision = right_panel_rev;

                    if this.sync_right_panel_visibility(store.read(cx)) {
                        should_notify = true;
                    }
                }

                if models_refreshing_rev != this.last_provider_models_refreshing_revision {
                    this.last_provider_models_refreshing_revision = models_refreshing_rev;

                    this.sync_composer_models_refreshing(cx);
                }

                if should_notify {
                    cx.notify();
                }

                return;
            }

            let right_panel_rev_changed = right_panel_rev != this.last_right_panel_revision;
            let right_width_changed = !this.right_panel_sizing.approx_eq(live_right_sizing);

            let models_refreshing_rev_changed =
                models_refreshing_rev != this.last_provider_models_refreshing_revision;

            this.last_data_revision = data_rev;
            this.last_drawer_height_revision = drawer_rev;
            this.last_right_panel_revision = right_panel_rev;
            this.last_right_panel_width_revision = right_width_rev;
            this.last_provider_models_refreshing_revision = models_refreshing_rev;

            if right_width_changed {
                this.right_panel_sizing = live_right_sizing;
                this.animate_right_panel = false;
            }

            let next = store.read(cx).active_content_slice();

            let mut synced_chat = false;

            if this.last_slice != next {
                let frame_rate_changed = this.last_slice.frame_rate_limit != next.frame_rate_limit;

                let external_images_changed =
                    this.last_slice.auto_load_external_images != next.auto_load_external_images;

                let monitoring_enabled_now = !this.last_slice.monitor_external_session_changes
                    && next.monitor_external_session_changes;

                let terminal_prefs_changed =
                    this.last_terminal_prefs_revision != next.terminal_prefs_revision;

                let frame_rate_only = frame_rate_changed && {
                    let mut normalized = next.clone();

                    normalized.frame_rate_limit = this.last_slice.frame_rate_limit;

                    this.last_slice == normalized
                };

                let external_images_only = external_images_changed && {
                    let mut normalized = next.clone();

                    normalized.auto_load_external_images =
                        this.last_slice.auto_load_external_images;

                    this.last_slice == normalized
                };

                let terminal_prefs_only = terminal_prefs_changed && {
                    let mut normalized = next.clone();

                    normalized.terminal_prefs_revision = this.last_slice.terminal_prefs_revision;

                    this.last_slice == normalized
                };

                let non_structural_metadata_only =
                    active_content_non_structural_only(&this.last_slice, &next);

                let entered_workspace = this.last_slice.active_surface != ActiveSurface::Workspace
                    && next.active_surface == ActiveSurface::Workspace;

                let switched_chat = this.last_slice.active_chat.as_ref().map(|c| &c.chat_id)
                    != next.active_chat.as_ref().map(|c| &c.chat_id);

                let active_terminal_toggled =
                    this.last_slice.active_terminal.is_some() != next.active_terminal.is_some();

                let next_drawer_open = slice_drawer_open(&next);

                let drawer_height_changed =
                    this.last_slice.terminal_drawer_height != next.terminal_drawer_height;

                if switched_chat || active_terminal_toggled || entered_workspace {
                    this.animate_terminal_drawer = false;
                    this.animate_right_panel = false;
                } else if this.terminal_drawer_open != next_drawer_open {
                    this.animate_terminal_drawer = true;
                } else if drawer_height_changed {
                    this.animate_terminal_drawer = false;
                }

                this.terminal_drawer_open = next_drawer_open;
                this.last_slice = next;

                if frame_rate_changed {
                    this.propagate_frame_rate_limit(cx);
                }

                if external_images_changed {
                    this.propagate_auto_load_external_images(cx);
                }

                if terminal_prefs_changed {
                    this.last_terminal_prefs_revision = this.last_slice.terminal_prefs_revision;

                    this.propagate_terminal_preferences(cx);
                }

                if !frame_rate_only
                    && !external_images_only
                    && !terminal_prefs_only
                    && !non_structural_metadata_only
                {
                    this.sync_active_chat(entered_workspace, cx);
                    this.sync_active_terminals(cx);

                    synced_chat = true;

                    if monitoring_enabled_now {
                        this.check_external_sync_in_background(true, cx);
                    }

                    cx.notify();
                } else if this.prune_hosted_terminals(cx) {
                    this.sync_drawer_pane(cx);
                }
            } else {
                this.prune_composer_drafts(cx);

                if this.prune_hosted_terminals(cx) {
                    this.sync_drawer_pane(cx);
                }
            }

            if !synced_chat {
                let mut should_notify =
                    right_width_changed && this.right_panel_open && !this.right_panel_maximized;

                if right_panel_rev_changed && this.sync_right_panel_visibility(store.read(cx)) {
                    should_notify = true;
                }

                if models_refreshing_rev_changed {
                    this.sync_composer_models_refreshing(cx);
                }

                if should_notify {
                    cx.notify();
                }
            }

            this.sync_git_branch_polling(cx);
        });

        let minimap_sub = cx.subscribe(&minimap, |this, _minimap, event, cx| {
            this.handle_minimap_event(event, cx);
        });

        let composer_sub =
            cx.subscribe_in(&composer, window, |this, _composer, event, window, cx| {
                this.handle_composer_event(event, window, cx);
            });

        let drawer_sub = cx.subscribe(&terminal_drawer_pane, |this, _drawer, action, cx| {
            this.handle_terminal_drawer_action(action, cx);
        });

        let right_sidebar_sub =
            cx.subscribe(&right_sidebar, |this, _panel, event, cx| match event {
                RightSidebarEvent::ChatViewEvent(chat_event) => {
                    this.handle_chat_view_event(chat_event, cx);
                }
            });

        let running_tray_sub =
            cx.subscribe(&running_items_tray, |this, _tray, event, cx| match event {
                RunningItemsTrayEvent::OpenSubagent {
                    chat_id,
                    subagent_id,
                } => {
                    this.open_subagent_sheet(chat_id.clone(), subagent_id.clone(), cx);
                }
                RunningItemsTrayEvent::StopSubagent {
                    chat_id,
                    subagent_id,
                } => {
                    this.stop_subagent_for_chat(chat_id.clone(), subagent_id.clone(), cx);
                }
                RunningItemsTrayEvent::OpenBackgroundTask { chat_id, task_id } => {
                    this.open_background_task_sheet(chat_id.clone(), task_id.clone(), cx);
                }
                RunningItemsTrayEvent::StopBackgroundTask { chat_id, task_id } => {
                    this.stop_background_task_for_chat(chat_id.clone(), task_id.clone(), cx);
                }
            });

        let trust_modal_sub = cx.subscribe(&trust_modal, |this, _modal, event, cx| {
            this.trust_modal_open = false;

            this.resolve_workspace_trust(
                event.pending.clone(),
                event.approval,
                event.continue_prompt,
                cx,
            );
        });

        let overlays_sub = cx.observe(&overlays, |this, overlays, cx| {
            let cmd = overlays
                .read(cx)
                .terminal_command_request()
                .map(|(seq, command)| (seq, command.clone()));

            if let Some((seq, command)) = cmd
                && seq != this.last_terminal_cmd_seq
            {
                this.last_terminal_cmd_seq = seq;

                match command {
                    TerminalControlCommand::Clear(term_id) => this.clear_terminal(&term_id, cx),
                    TerminalControlCommand::Restart(term_id) => this.restart_terminal(&term_id, cx),
                }
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|this, cx| {
            this.propagate_terminal_themes(cx);

            cx.notify();
        });

        let locale_sub = cx.observe_global::<UiLocale>(|this, cx| {
            this.propagate_terminal_labels(cx);
            this.sync_drawer_pane(cx);

            cx.notify();
        });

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
            right_panel_open,
            right_panel_maximized,
            right_panel_sizing,
            animate_right_panel: false,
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
            terminal_pending: HashMap::new(),
            last_terminal_cmd_seq: 0,
            last_terminal_prefs_revision,
            last_data_revision,
            last_drawer_height_revision,
            last_right_panel_revision,
            last_right_panel_width_revision,
            last_provider_models_refreshing_revision,
            active_terminal_id: None,
            chat_states: HashMap::new(),
            next_trust_check_gen: 0,
            last_external_sync_check_at: None,
            workspace_commands_cache: RefCell::new(HashMap::new()),
            active_chat_id: None,
            subagent_sheet: None,
            background_task_sheet: None,
            last_git_cwd: None,
            git_poll_task: None,
            window_handle,
            window_visible,
            window_active,
            display_refresh_interval,
            render_count: Cell::new(0),
            #[cfg(test)]
            allow_local_pty_spawn: false,
            _subscriptions: vec![
                store_sub,
                minimap_sub,
                composer_sub,
                drawer_sub,
                right_sidebar_sub,
                running_tray_sub,
                trust_modal_sub,
                overlays_sub,
                theme_sub,
                locale_sub,
            ],
        };

        pane.sync_active_chat(false, cx);
        pane.sync_active_terminals(cx);
        pane.check_external_sync_in_background(true, cx);

        pane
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
        let mut chat_ui_bytes = HashMap::with_capacity(self.cached_views.len());

        for (chat_id, entry) in &self.cached_views {
            chat_ui_bytes.insert(chat_id.clone(), entry.pane.read(cx).estimate_memory_bytes());
        }

        let mut terminal_ui_stats = HashMap::with_capacity(self.hosted_terminals.len());

        for (term_id, hosted) in &self.hosted_terminals {
            terminal_ui_stats.insert(
                term_id.clone(),
                hosted.pane.read(cx).estimated_ui_memory_bytes(),
            );
        }

        WorkspaceUiMemorySnapshot {
            chat_ui_bytes,
            terminal_ui_stats,
        }
    }

    pub(crate) fn flush_pending_drafts(&mut self, cx: &mut gpui::App) {
        self.composer.update(cx, |composer, cx| {
            composer.flush_pending_draft(cx);
        });

        self.right_sidebar.update(cx, |sidebar, cx| {
            sidebar.flush_pending_drafts(cx);
        });
    }

    pub fn set_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.window_active == active {
            return;
        }

        self.window_active = active;

        if !active {
            self.flush_pending_drafts(cx);
        } else if self.window_visible {
            self.refresh_active_git_branch(cx);
            self.check_external_sync_in_background(false, cx);
        }

        self.sync_git_branch_polling(cx);
    }

    pub fn set_window_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.window_visible == visible {
            return;
        }

        self.window_visible = visible;

        self.composer.update(cx, |composer, cx| {
            composer.set_window_visible(visible, cx);
        });

        self.status_bar.update(cx, |bar, cx| {
            bar.set_window_visible(visible, cx);
        });

        let panes: Vec<Entity<ChatView>> = self
            .cached_views
            .values()
            .map(|entry| entry.pane.clone())
            .collect();

        for pane in panes {
            pane.update(cx, |pane, cx| {
                pane.set_window_visible(visible, cx);
            });
        }

        if let Some((_, sheet, _)) = &self.subagent_sheet {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.set_window_visible(visible, cx);
            });
        }

        if let Some((_, sheet, _)) = &self.background_task_sheet {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.set_window_visible(visible, cx);
            });
        }

        self.right_sidebar.update(cx, |panel, cx| {
            panel.set_window_visible(visible, cx);
        });

        self.sync_terminal_visibility(cx);

        if visible {
            self.sync_composer_for_active_chat(cx);
            self.sync_status_bar_metrics_for_active_chat(cx);
            self.refresh_active_git_branch(cx);
        }

        self.sync_git_branch_polling(cx);
    }

    fn should_poll_git_branch(&self, cx: &App) -> bool {
        if !self.window_visible || !self.window_active {
            return false;
        }

        let Some(chat) = self.last_slice.active_chat.as_ref() else {
            return false;
        };

        if chat.hibernated {
            return false;
        }

        let show_git_branch = self
            .store
            .read(cx)
            .status_bar_prefs_slice()
            .items
            .iter()
            .any(|item| item.id == StatusBarItemId::GitBranch && item.visible);

        if !show_git_branch {
            return false;
        }

        let phase = self
            .cached_views
            .get(&chat.chat_id)
            .map_or(chat.phase, |entry| entry.pane.read(cx).slots().phase);

        matches!(
            phase,
            ChatPhase::Prompting | ChatPhase::AwaitingPermission | ChatPhase::Cancelling
        )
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

                let keep_going = this
                    .update(cx, |this, cx| {
                        if !this.should_poll_git_branch(cx) {
                            this.git_poll_task = None;

                            return false;
                        }

                        this.refresh_active_git_branch(cx);

                        true
                    })
                    .unwrap_or(false);

                if !keep_going {
                    break;
                }
            }
        }));
    }

    pub fn set_display_refresh_interval(
        &mut self,
        interval: Option<Duration>,
        cx: &mut Context<Self>,
    ) {
        if self.display_refresh_interval == interval {
            return;
        }

        self.display_refresh_interval = interval;

        let panes: Vec<Entity<ChatView>> = self
            .cached_views
            .values()
            .map(|entry| entry.pane.clone())
            .collect();

        for pane in panes {
            pane.update(cx, |pane, _cx| {
                pane.set_display_refresh_interval(interval);
            });
        }

        self.right_sidebar.update(cx, |panel, cx| {
            panel.set_display_refresh_interval(interval, cx);
        });
    }

    fn propagate_frame_rate_limit(&self, cx: &mut Context<Self>) {
        let limit = self.last_slice.frame_rate_limit;

        let panes: Vec<Entity<ChatView>> = self
            .cached_views
            .values()
            .map(|entry| entry.pane.clone())
            .collect();

        for pane in panes {
            pane.update(cx, |pane, cx| {
                pane.set_frame_rate_limit(limit, cx);
            });
        }

        if let Some((_, sheet, _)) = &self.subagent_sheet {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.set_frame_rate_limit(limit, cx);
            });
        }

        self.right_sidebar.update(cx, |panel, cx| {
            panel.set_frame_rate_limit(limit, cx);
        });
    }

    fn propagate_auto_load_external_images(&self, cx: &mut Context<Self>) {
        let enabled = self.last_slice.auto_load_external_images;

        let panes: Vec<Entity<ChatView>> = self
            .cached_views
            .values()
            .map(|entry| entry.pane.clone())
            .collect();

        for pane in panes {
            pane.update(cx, |pane, cx| {
                pane.set_auto_load_external_images(enabled, cx);
            });
        }

        if let Some((_, sheet, _)) = &self.subagent_sheet {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.set_auto_load_external_images(enabled, cx);
            });
        }
    }

    fn sync_status_bar_metrics_for_active_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self.active_chat_id.as_ref() else {
            return;
        };

        let Some(entry) = self.cached_views.get(chat_id) else {
            return;
        };

        let (metrics, phase) = {
            let pane_ref = entry.pane.read(cx);

            (pane_ref.latest_metrics().cloned(), pane_ref.slots().phase)
        };

        self.status_bar.update(cx, |bar, cx| {
            bar.set_phase(phase, cx);
            bar.set_metrics(metrics, cx);
        });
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

        if self.right_panel_open
            && self.right_panel_maximized
            && self.last_slice.active_terminal.is_none()
        {
            self.right_sidebar.update(cx, |panel, cx| {
                let _ = panel.open_active_side_find(window, cx);
            });

            return;
        }

        if let Some((_, sheet, _)) = &self.subagent_sheet {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.open_find(window, cx);
            });

            return;
        }

        let Some(chat_id) = &self.active_chat_id else {
            return;
        };

        let Some(entry) = self.cached_views.get(chat_id) else {
            return;
        };

        let pane = entry.pane.clone();

        pane.update(cx, |pane, cx| {
            pane.open_find(window, cx);
        });
    }

    /// Focuses the composer input, or quotes the current message selection into it if non-empty.
    pub fn focus_or_quote_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }

        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        if self.right_panel_maximized {
            self.store.update(cx, |store, cx| {
                store.set_right_panel_maximized(&chat_id, false, cx);
            });
        }

        if let Some(pane) = self
            .cached_views
            .get(&chat_id)
            .map(|entry| entry.pane.clone())
            && pane.read(cx).has_non_whitespace_selection()
        {
            if pane.read(cx).selection_needs_async_extract() {
                let weak_ws = cx.weak_entity();
                let window_handle = window.window_handle();

                pane.update(cx, |pane, cx| {
                    pane.extract_selected_text_for_action(cx, move |selected, _pane, cx| {
                        let apply = |this: &mut Self,
                                     mut window: Option<&mut Window>,
                                     cx: &mut Context<Self>| {
                            let quoted = this.composer.update(cx, |composer, cx| {
                                composer.insert_quote(selected.as_ref(), window.as_deref_mut(), cx)
                            });

                            if quoted {
                                let msg = tr!(cx, "chat.quoted_to_input");

                                this.overlays.toast_ok(msg, None, cx);
                            } else if let Some(window) = window {
                                let handle = this.composer_focus_handle(cx);

                                window.focus(&handle, cx);
                            }
                        };

                        if window_handle
                            .update(cx, |_, window, cx| {
                                let _ = weak_ws.update(cx, |this, cx| {
                                    apply(this, Some(window), cx);
                                });
                            })
                            .is_err()
                        {
                            let _ = weak_ws.update(cx, |this, cx| {
                                apply(this, None, cx);
                            });
                        }
                    });
                });

                return;
            }

            let selected = pane.read(cx).selected_text();

            if !selected.trim().is_empty() {
                let quoted = self.composer.update(cx, |composer, cx| {
                    composer.insert_quote(&selected, Some(window), cx)
                });

                if quoted {
                    let msg = tr!(cx, "chat.quoted_to_input");

                    self.overlays.toast_ok(msg, None, cx);

                    return;
                }
            }
        }

        let handle = self.composer_focus_handle(cx);

        window.focus(&handle, cx);
    }

    /// Toggles the per-chat auxiliary right sidebar and synchronizes keyboard focus:
    /// - Opening focuses the active side chat input when a side tab is open (keeping the
    ///   empty/history view intact without creating an empty side chat record when no tab
    ///   is open).
    /// - Closing immediately returns focus to the main composer when appropriate so keystrokes
    ///   do not land in the collapsing side panel during the close animation.
    pub fn toggle_right_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace
            || self.last_slice.active_terminal.is_some()
        {
            return;
        }

        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        let was_open = self.store.read(cx).is_right_panel_open(&chat_id);

        if was_open {
            let focus_was_in_right_sidebar =
                self.right_sidebar.read(cx).contains_focused(window, cx);

            self.store.update(cx, |store, cx| {
                store.set_right_panel_open(&chat_id, false, cx);
            });

            let focus_in_terminal_drawer = self.terminal_drawer_open
                && self
                    .last_slice
                    .active_chat_drawer
                    .as_ref()
                    .and_then(|drawer| self.hosted_terminals.get(&drawer.id))
                    .is_some_and(|hosted| {
                        hosted
                            .pane
                            .read(cx)
                            .focus_handle(cx)
                            .contains_focused(window, cx)
                    });

            if (focus_was_in_right_sidebar || !focus_in_terminal_drawer)
                && self.should_focus_composer(focus_was_in_right_sidebar, cx)
            {
                let handle = self.composer_focus_handle(cx);

                window.focus(&handle, cx);
            }
        } else {
            self.store.update(cx, |store, cx| {
                store.set_right_panel_open(&chat_id, true, cx);
            });

            self.right_sidebar.update(cx, |panel, cx| {
                let _ = panel.focus_active_side_input(window, cx);
            });
        }
    }

    /// Expands the auxiliary right sidebar and either quotes the current transcript selection
    /// into a side chat or focuses the side chat input (creating a new side tab if none is open).
    pub fn focus_or_quote_side_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace
            || self.last_slice.active_terminal.is_some()
            || self.active_chat_id.is_none()
        {
            return;
        }

        let selected = if let Some((_, sheet, _)) = &self.subagent_sheet {
            let sheet = sheet.clone();

            if !sheet.read(cx).has_non_whitespace_selection(cx) {
                None
            } else if sheet.read(cx).selection_needs_async_extract(cx) {
                let weak_ws = cx.weak_entity();
                let window_handle = window.window_handle();

                sheet.update(cx, |sheet, cx| {
                    sheet.extract_selected_text_for_action(cx, move |text, cx| {
                        if window_handle
                            .update(cx, |_, window, cx| {
                                let _ = weak_ws.update(cx, |this, cx| {
                                    this.close_subagent_sheet(true, false, cx);

                                    this.open_side_chat_with_optional_quote(
                                        Some(text.to_string()),
                                        Some(window),
                                        cx,
                                    );
                                });
                            })
                            .is_err()
                        {
                            let _ = weak_ws.update(cx, |this, cx| {
                                this.close_subagent_sheet(true, false, cx);

                                this.open_side_chat_with_optional_quote(
                                    Some(text.to_string()),
                                    None,
                                    cx,
                                );
                            });
                        }
                    });
                });

                return;
            } else {
                let text = sheet.read(cx).selected_text(cx);

                if !text.trim().is_empty() {
                    sheet.update(cx, |sheet, cx| sheet.clear_selection(cx));
                    self.close_subagent_sheet(true, false, cx);

                    Some(text)
                } else {
                    None
                }
            }
        } else if let Some(chat_id) = self.active_chat_id.as_ref()
            && let Some(entry) = self.cached_views.get(chat_id)
        {
            let pane = entry.pane.clone();

            if !pane.read(cx).has_non_whitespace_selection() {
                None
            } else if pane.read(cx).selection_needs_async_extract() {
                let weak_ws = cx.weak_entity();
                let window_handle = window.window_handle();

                pane.update(cx, |pane, cx| {
                    pane.extract_selected_text_for_action(cx, move |text, pane, cx| {
                        pane.clear_selection(cx);

                        if window_handle
                            .update(cx, |_, window, cx| {
                                let _ = weak_ws.update(cx, |this, cx| {
                                    this.open_side_chat_with_optional_quote(
                                        Some(text.to_string()),
                                        Some(window),
                                        cx,
                                    );
                                });
                            })
                            .is_err()
                        {
                            let _ = weak_ws.update(cx, |this, cx| {
                                this.open_side_chat_with_optional_quote(
                                    Some(text.to_string()),
                                    None,
                                    cx,
                                );
                            });
                        }
                    });
                });

                return;
            } else {
                let text = pane.read(cx).selected_text();

                if !text.trim().is_empty() {
                    pane.update(cx, |pane, cx| pane.clear_selection(cx));

                    Some(text)
                } else {
                    None
                }
            }
        } else {
            None
        };

        self.open_side_chat_with_optional_quote(selected, Some(window), cx);
    }

    pub(super) fn open_side_chat_with_optional_quote(
        &mut self,
        quote: Option<String>,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.last_slice.active_surface != ActiveSurface::Workspace
            || self.last_slice.active_terminal.is_some()
        {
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

        if let Some(side_chat_id) = active_side_id {
            self.store.update(cx, |store, cx| {
                store.set_right_panel_open(&parent_chat_id, true, cx);
            });

            let quoted = self.right_sidebar.update(cx, |panel, cx| {
                panel.queue_quote_or_focus_for_side_chat(side_chat_id, normalized_quote, window, cx)
            });

            if quoted {
                let msg = tr!(cx, "side_chat.quoted_to_input");

                self.overlays.toast_ok(msg, None, cx);
            }

            return;
        }

        if let Some(pending_quotes) = self.pending_side_chat_creates.get_mut(&parent_chat_id) {
            if let Some(text) = normalized_quote {
                pending_quotes.push(text);
            }

            return;
        }

        let initial_quotes = normalized_quote.into_iter().collect();

        self.pending_side_chat_creates
            .insert(parent_chat_id.clone(), initial_quotes);

        let task = self.store.update(cx, |store, cx| {
            store.create_side_chat(&parent_chat_id, None, cx)
        });

        let window_handle = self.window_handle;

        cx.spawn(async move |this, cx| match task.await {
            Ok(entry) => {
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        let pending_quotes = this
                            .pending_side_chat_creates
                            .remove(&parent_chat_id)
                            .unwrap_or_default();

                        if this.active_chat_id.as_ref() != Some(&parent_chat_id)
                            || this.last_slice.active_surface != ActiveSurface::Workspace
                            || this.last_slice.active_terminal.is_some()
                        {
                            return;
                        }

                        let mut quoted_any = false;

                        if pending_quotes.is_empty() {
                            this.right_sidebar.update(cx, |panel, cx| {
                                panel.queue_quote_or_focus_for_side_chat(
                                    entry.chat_id.clone(),
                                    None,
                                    Some(window),
                                    cx,
                                );
                            });
                        } else {
                            for quote_text in pending_quotes {
                                let inserted = this.right_sidebar.update(cx, |panel, cx| {
                                    panel.queue_quote_or_focus_for_side_chat(
                                        entry.chat_id.clone(),
                                        Some(quote_text),
                                        Some(window),
                                        cx,
                                    )
                                });

                                quoted_any |= inserted;
                            }
                        }

                        if quoted_any {
                            let msg = tr!(cx, "side_chat.quoted_to_input");

                            this.overlays.toast_ok(msg, None, cx);
                        }
                    });
                });
            }
            Err(err) => {
                let _ = this.update(cx, |this, cx| {
                    this.pending_side_chat_creates.remove(&parent_chat_id);

                    let msg = tr!(cx, "side_chat.create_failed");

                    this.overlays
                        .toast_err(msg, Some(SharedString::from(err.to_string())), cx);
                });
            }
        })
        .detach();
    }

    /// Toggles the composer model/options picker popover when available for the active chat.
    pub fn toggle_active_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return;
        }

        let Some(chat_id) = self.active_chat_id.clone() else {
            return;
        };

        if self.right_panel_maximized {
            self.store.update(cx, |store, cx| {
                store.set_right_panel_maximized(&chat_id, false, cx);
            });
        }

        self.composer.update(cx, |composer, cx| {
            let _ = composer.toggle_model_picker(window, cx);
        });
    }

    /// Cancels the active chat turn (or pending trust check) when generation is in progress.
    pub fn cancel_active_turn_if_running(&mut self, cx: &mut Context<Self>) -> bool {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return false;
        }

        let Some(chat_id) = self.active_chat_id.clone() else {
            return false;
        };

        if self.cancel_pending_trust_check(&chat_id, cx) {
            return true;
        }

        let is_running = self.composer.read(cx).is_running_turn()
            || self.last_slice.active_chat.as_ref().is_some_and(|chat| {
                chat.chat_id == chat_id && !chat.hibernated && chat.phase.is_working()
            });

        if !is_running {
            return false;
        }

        self.dispatch_cancel_turn(chat_id, cx);

        true
    }

    pub(super) fn dispatch_cancel_turn(&mut self, chat_id: ChatId, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).runtime().clone();
        let overlays = self.overlays.downgrade();

        bridge.cancel_turn(chat_id, cx, move |result, async_cx| {
            if let Err(err) = result {
                overlays.toast_err_async(
                    "Failed to stop turn",
                    Some(SharedString::from(err)),
                    async_cx,
                );
            }
        });
    }

    pub(crate) fn handle_global_escape_stop(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.last_slice.active_surface != ActiveSurface::Workspace {
            return false;
        }

        if let Some(chat_id) = &self.active_chat_id
            && let Some(entry) = self.cached_views.get(chat_id)
            && entry.pane.read(cx).is_find_open()
        {
            let pane = entry.pane.clone();

            pane.update(cx, |pane, cx| pane.close_find(cx));

            return true;
        }

        let dismissed = self.composer.update(cx, |composer, cx| {
            composer.dismiss_transient_ui(Some(window), cx)
        });

        if dismissed {
            return true;
        }

        if is_escape_bound_to_stop_generation(cx) {
            return self.cancel_active_turn_if_running(cx);
        }

        false
    }

    #[cfg(test)]
    pub(crate) fn active_chat_view_for_test(&self) -> Option<Entity<ChatView>> {
        self.active_chat_id
            .as_ref()
            .and_then(|id| self.cached_views.get(id))
            .map(|entry| entry.pane.clone())
    }

    fn should_focus_composer(&self, allow_when_find_open: bool, cx: &App) -> bool {
        let blocked_by_find = !allow_when_find_open
            && self
                .active_chat_id
                .as_ref()
                .and_then(|id| self.cached_views.get(id))
                .is_some_and(|entry| entry.pane.read(cx).is_find_open());

        self.last_slice.active_surface == ActiveSurface::Workspace
            && self.last_slice.active_terminal.is_none()
            && self.active_chat_id.is_some()
            && !self.right_panel_maximized
            && !blocked_by_find
            && self.subagent_sheet.is_none()
            && !self.trust_modal_open
            && !self.overlays.read(cx).has_blocking_modal()
    }

    fn sync_right_panel_visibility(&mut self, store: &AppState) -> bool {
        let (next_right_open, next_right_maximized) = self
            .active_chat_id
            .as_ref()
            .map(|chat_id| {
                (
                    store.is_right_panel_open(chat_id),
                    store.is_right_panel_maximized(chat_id),
                )
            })
            .unwrap_or((false, false));

        if self.right_panel_open == next_right_open
            && self.right_panel_maximized == next_right_maximized
        {
            return false;
        }

        let involves_maximize = self.right_panel_maximized || next_right_maximized;

        self.right_panel_open = next_right_open;
        self.right_panel_maximized = next_right_maximized;
        self.animate_right_panel = !involves_maximize;

        true
    }

    pub(crate) fn focus_active_side_input_if_maximized(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.right_panel_open
            || !self.right_panel_maximized
            || self.last_slice.active_surface != ActiveSurface::Workspace
            || self.last_slice.active_terminal.is_some()
        {
            return false;
        }

        self.right_sidebar
            .update(cx, |panel, cx| panel.focus_active_side_input(window, cx))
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
        let weak_self = cx.weak_entity();
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let Some(this) = weak_self.upgrade() else {
                return;
            };

            let focus_handle = {
                let view = this.read(cx);

                if !view.should_focus_composer(allow_when_find_open, cx) {
                    return;
                }

                view.composer.read(cx).input_focus_handle(cx)
            };

            let _ = window_handle.update(cx, |_root, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });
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
        if let Some((_, sheet, _)) = &self.subagent_sheet {
            if event.keystroke.key == "escape" {
                let sheet = sheet.clone();
                let closed_find = sheet.update(cx, |sheet, cx| sheet.close_find_if_open(cx));

                if !closed_find {
                    self.close_subagent_sheet(true, true, cx);
                }

                return true;
            }

            return false;
        }

        if self.background_task_sheet.is_some() {
            if event.keystroke.key == "escape" {
                self.background_task_sheet = None;

                cx.notify();

                return true;
            }

            return false;
        }

        if self.right_panel_open && event.keystroke.key == "escape" {
            let handled = self
                .right_sidebar
                .update(cx, |panel, cx| panel.handle_escape_if_focused(window, cx));

            if handled {
                return true;
            }
        }

        self.composer.update(cx, |composer, cx| {
            composer.handle_question_key_down(event, window, cx)
        })
    }

    pub fn load_rewound_draft(
        &mut self,
        draft: &RewoundPromptDraft,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.composer.update(cx, |composer, cx| {
            composer.load_rewound_draft(draft, window, cx);
        });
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
        self.hosted_terminals
            .get(id)
            .map(|entry| entry.pane.clone())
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

        let (config, term_theme, labels) = {
            let store = self.store.read(cx);

            let ws_root = store
                .workspaces()
                .iter()
                .find(|ws| ws.id == summary.workspace_id)
                .map(|ws| ws.root_path.as_str());

            (
                build_terminal_config(store, ws_root),
                build_terminal_theme(store, summary.profile_id.as_ref(), cx.theme()),
                build_terminal_action_labels(cx),
            )
        };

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
    pub(crate) fn active_chat_view(&self) -> Option<Entity<ChatView>> {
        let id = self.active_chat_id.as_ref()?;

        self.cached_views.get(id).map(|entry| entry.pane.clone())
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

    #[cfg(test)]
    pub(crate) fn subagent_sheet(&self) -> Option<&Entity<SubagentSheet>> {
        self.subagent_sheet.as_ref().map(|(_, sheet, _)| sheet)
    }

    pub(super) fn cancel_earlier_find_load(
        &mut self,
        reset_pane_flag: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some((prev_chat_id, _task)) = self.earlier_find_load_task.take()
            && reset_pane_flag
            && let Some(entry) = self.cached_views.get(&prev_chat_id)
        {
            entry.pane.update(cx, |pane, cx| {
                pane.finish_earlier_find_load(false, cx);
            });
        }
    }

    fn sync_active_chat(&mut self, entered_workspace: bool, cx: &mut Context<Self>) {
        self.prune_cached_views(cx);

        let Some(chat) = self.last_slice.active_chat.clone() else {
            self.active_chat_id = None;
            self.last_git_cwd = None;
            self.minimap_jump_task = None;
            self.earlier_find_task = None;

            self.cancel_earlier_find_load(true, cx);

            self.close_subagent_sheet(false, false, cx);

            self.overlays.update(cx, |overlays, cx| {
                overlays.dismiss_cache_expired_confirm_if_chat_mismatch(None, cx);
            });

            self.minimap.update(cx, |minimap, cx| {
                minimap.clear(cx);
            });

            self.chat_host.clear(cx);

            self.clear_running_items_tray(cx);

            self.composer.update(cx, |composer, cx| {
                composer.sync_session(ComposerSessionState::default(), cx);
            });

            self.prune_composer_drafts(cx);

            self.status_bar.update(cx, |bar, cx| {
                bar.set_has_workspace(false, cx);
                bar.set_phase(ChatPhase::Idle, cx);
                bar.set_git_branch(None, cx);
                bar.set_metrics(None, cx);
            });

            self.git_poll_task = None;
            self.right_panel_open = false;
            self.right_panel_maximized = false;
            self.animate_right_panel = false;

            self.right_sidebar.update(cx, |panel, cx| {
                panel.set_parent_chat(None, cx);
            });

            return;
        };

        if chat.hibernated {
            self.active_chat_id = None;
            self.minimap_jump_task = None;
            self.earlier_find_task = None;

            self.cancel_earlier_find_load(true, cx);

            self.git_poll_task = None;
            self.right_panel_open = false;
            self.right_panel_maximized = false;
            self.animate_right_panel = false;

            self.right_sidebar.update(cx, |panel, cx| {
                panel.set_parent_chat(None, cx);
            });

            self.close_subagent_sheet(false, false, cx);

            self.overlays.update(cx, |overlays, cx| {
                overlays.dismiss_cache_expired_confirm_if_chat_mismatch(None, cx);
            });

            self.minimap.update(cx, |minimap, cx| {
                minimap.clear(cx);
            });

            self.chat_host.clear(cx);

            self.clear_running_items_tray(cx);

            self.composer.update(cx, |composer, cx| {
                composer.sync_session(ComposerSessionState::default(), cx);
            });

            self.prune_composer_drafts(cx);

            self.status_bar.update(cx, |bar, cx| {
                bar.set_phase(ChatPhase::Idle, cx);
                bar.set_metrics(None, cx);
            });

            return;
        }

        let chat_id = chat.chat_id.clone();

        let workspace_name = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| chat.cwd.clone());

        let workspace_root = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| SharedString::from(ws.root_path.clone()))
            .or_else(|| {
                (!chat.cwd.trim().is_empty()).then(|| SharedString::from(chat.cwd.clone()))
            });

        let switched_chat = self.active_chat_id.as_ref() != Some(&chat_id);

        if switched_chat
            && self
                .earlier_find_load_task
                .as_ref()
                .is_some_and(|(id, _)| id != &chat_id)
        {
            self.cancel_earlier_find_load(true, cx);
        }

        let (next_right_open, next_right_maximized) = {
            let s = self.store.read(cx);

            (
                s.is_right_panel_open(&chat_id),
                s.is_right_panel_maximized(&chat_id),
            )
        };

        if switched_chat || entered_workspace || self.right_panel_maximized || next_right_maximized
        {
            self.animate_right_panel = false;
        } else if self.right_panel_open != next_right_open {
            self.animate_right_panel = true;
        }

        self.right_panel_open = next_right_open;
        self.right_panel_maximized = next_right_maximized;

        self.right_sidebar.update(cx, |panel, cx| {
            panel.set_parent_chat(
                Some(ParentChatContext {
                    chat_id: chat_id.clone(),
                    workspace_name,
                    workspace_root,
                }),
                cx,
            );
        });

        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_cache_expired_confirm_if_chat_mismatch(Some(&chat_id), cx);
        });

        let runtime_ready = self.last_slice.runtime_ready;
        let chat_width = self.last_slice.chat_width;
        let auto_load_external_images = self.last_slice.auto_load_external_images;

        let needs_attach = match self.cached_views.get(&chat_id) {
            None => true,
            Some(entry) => runtime_ready && !entry.attached_live,
        };

        if needs_attach {
            self.attach_chat_entry(&chat, cx);
        }

        let chat_switched = self.active_chat_id.as_ref() != Some(&chat_id);

        self.active_chat_id = Some(chat_id.clone());

        if let Some(entry) = self.cached_views.get(&chat_id) {
            let pane = entry.pane.clone();
            let fork_info = self.resolve_fork_banner_info(&chat);

            pane.update(cx, |pane, cx| {
                pane.set_chat_width(chat_width, cx);
                pane.set_auto_load_external_images(auto_load_external_images, cx);
                pane.set_fork_info(fork_info, cx);
            });

            let (composer_state, metrics, phase, minimap_state, tray_slots, subagents_docked) = {
                let pane_ref = pane.read(cx);
                let slots = pane_ref.slots();
                let is_live = self.store.read(cx).runtime().is_chat_live(&chat_id);

                (
                    self.build_composer_session_state(
                        &chat,
                        is_live,
                        slots,
                        pane_ref.is_plan_docked(),
                        cx,
                    ),
                    pane_ref.latest_metrics().cloned(),
                    slots.phase,
                    pane_ref.minimap_sync_state(),
                    slots.clone(),
                    pane_ref.is_subagents_docked(),
                )
            };

            let has_workspace = self.last_slice.active_workspace.is_some();

            self.minimap.update(cx, |minimap, cx| {
                minimap.sync_state(minimap_state, cx);
            });

            self.chat_host.bind_chat(&pane, cx);

            self.sync_running_items_tray(&chat_id, &tray_slots, subagents_docked, chat_width, cx);

            self.composer.update(cx, |composer, cx| {
                composer.sync_session(composer_state, cx);
            });

            self.prune_composer_drafts(cx);

            self.status_bar.update(cx, |bar, cx| {
                bar.set_has_workspace(has_workspace, cx);
                bar.set_phase(phase, cx);
                bar.set_metrics(metrics, cx);
            });

            if (chat_switched || entered_workspace)
                && self.last_slice.active_surface == ActiveSurface::Workspace
                && self.last_slice.active_terminal.is_none()
            {
                self.schedule_focus_composer_on_interaction(cx);
            }

            if chat_switched {
                self.check_external_sync_in_background(true, cx);
            }

            if let Some(jump) = self
                .store
                .update(cx, |store, _| store.take_pending_chat_jump(&chat_id))
            {
                let jumped = pane.update(cx, |pane, cx| {
                    pane.jump_to_search_hit(&jump.item_id, jump.turn, cx)
                });

                if !jumped && let Some(target_seq) = jump.seq.filter(|&seq| seq >= 0) {
                    let before_index = pane.read(cx).cursor().start_index;
                    let target_seq_usize = target_seq as usize;

                    if target_seq_usize < before_index {
                        let bridge = self.store.read(cx).runtime().clone();
                        let target_chat = chat_id.clone();
                        let target_item_id = jump.item_id.clone();
                        let target_turn = jump.turn;
                        let pane_weak = pane.downgrade();

                        let load_fut = bridge.load_history_through_seq(
                            &target_chat,
                            before_index,
                            target_seq_usize,
                            cx,
                        );

                        self.minimap_jump_task = Some(cx.spawn(async move |_this, cx| {
                            if let Ok(prepared) = load_fut.await {
                                let _ = pane_weak.update(cx, |pane, cx| {
                                    pane.prepend_preparsed_history_page(
                                        prepared.prepared_items,
                                        prepared.start_index,
                                        prepared.total_items,
                                        cx,
                                    );

                                    pane.jump_to_search_hit(&target_item_id, target_turn, cx);
                                });
                            }
                        }));
                    }
                }
            }
        }

        let has_pending_external_update = self
            .last_slice
            .active_chat_external_sync
            .as_ref()
            .is_some_and(|sync| {
                sync.chat_id == chat_id && sync.status == ExternalChatSyncState::Modified
            });

        if runtime_ready
            && !has_pending_external_update
            && self
                .store
                .update(cx, |store, _| store.take_pending_warm_chat(&chat_id))
        {
            self.warm_chat_in_background(&chat, cx);
        }

        if self.last_git_cwd.as_deref() != Some(chat.cwd.as_str()) {
            self.last_git_cwd = Some(chat.cwd.clone());

            self.status_bar.update(cx, |bar, cx| {
                bar.set_git_branch(None, cx);
            });

            self.fetch_git_branch(chat.cwd, cx);
        }

        self.sync_subagent_sheet_for_active_chat(&chat_id, chat_width, cx);
        self.sync_git_branch_polling(cx);
    }

    fn warm_chat_in_background(&mut self, chat: &ChatSummary, cx: &mut Context<Self>) {
        let (bridge, provider, auto_pre_trust) = {
            let store = self.store.read(cx);

            let provider = store
                .provider_by_id(&chat.provider_id)
                .or_else(|| store.default_provider())
                .cloned();

            (
                store.runtime().clone(),
                provider,
                store.preferences().auto_pre_trust_workspaces,
            )
        };

        let Some(provider) = provider else {
            return;
        };

        if bridge.is_chat_live(&chat.chat_id) {
            return;
        }

        if let Some(workspace) = self.last_slice.active_workspace.clone()
            && bridge.should_prepare_workspace_trust(&workspace, &provider, auto_pre_trust)
        {
            let trust_bridge = bridge.clone();
            let trust_provider = provider.clone();
            let chat_id = chat.chat_id.clone();
            let workspace_id = chat.workspace_id.clone();
            let cwd = chat.cwd.clone();

            let bg_task = cx.background_spawn(async move {
                trust_bridge
                    .prepare_workspace_trust(&workspace, &trust_provider, auto_pre_trust)
                    .await
            });

            cx.spawn(async move |this, cx| {
                let prepared = bg_task.await;

                if matches!(prepared, WorkspaceTrustPrepareResult::NeedsApproval { .. }) {
                    return;
                }

                let _ = this.update(cx, |this, cx| {
                    let still_open_and_awake = this
                        .store
                        .read(cx)
                        .chats()
                        .iter()
                        .any(|entry| entry.chat_id == chat_id && !entry.hibernated);

                    if !still_open_and_awake || this.store.read(cx).runtime().is_chat_live(&chat_id)
                    {
                        return;
                    }

                    this.start_background_warm_chat(chat_id, workspace_id, cwd, provider, cx);
                });
            })
            .detach();

            return;
        }

        self.start_background_warm_chat(
            chat.chat_id.clone(),
            chat.workspace_id.clone(),
            chat.cwd.clone(),
            provider,
            cx,
        );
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
            move |result, async_cx| {
                let _ = this_weak.update(async_cx, |this, cx| {
                    let still_open_and_awake = this
                        .store
                        .read(cx)
                        .chats()
                        .iter()
                        .any(|entry| entry.chat_id == target_chat_id && !entry.hibernated);

                    if !still_open_and_awake {
                        return;
                    }

                    match result {
                        Ok(()) => {
                            if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                                this.sync_composer_for_active_chat(cx);
                            }

                            this.check_external_sync_in_background(true, cx);
                        }
                        Err(err) if err.is_auth_required => {
                            let state = this.chat_state_mut(&target_chat_id);

                            let existing_retry = state
                                .auth_override
                                .as_ref()
                                .and_then(|entry| entry.retry_prompt.clone());

                            state.auth_override = Some(AuthRequiredOverride {
                                error_message: err.message,
                                retry_prompt: existing_retry,
                            });

                            this.store.update(cx, |store, cx| {
                                store.update_chat_phase(
                                    &target_chat_id,
                                    ChatPhase::AuthRequired,
                                    cx,
                                );
                            });

                            if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                                this.sync_composer_for_active_chat(cx);
                            }
                        }
                        Err(err) => {
                            warn!(
                                chat_id = target_chat_id.as_str(),
                                error = err.message.as_str(),
                                "background harness warm-up after resume failed"
                            );
                        }
                    }
                });
            },
        );
    }

    fn request_close_hibernated_chat(
        &mut self,
        chat_id: ChatId,
        display_title: String,
        cx: &mut Context<Self>,
    ) {
        let confirm_close = self.store.read(cx).preferences().confirm_before_close_tab;

        if confirm_close {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_chat(chat_id, display_title, false, cx);
            });

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.close_chat_tab(&chat_id, cx));

        if let Err(err) = result {
            self.overlays.toast_err(
                "Failed to close tab",
                Some(SharedString::from(err.to_string())),
                cx,
            );
        }
    }

    fn sync_composer_models_refreshing(&mut self, cx: &mut Context<Self>) {
        let refreshing = {
            let store = self.store.read(cx);

            self.last_slice.active_chat.as_ref().is_some_and(|chat| {
                store
                    .provider_by_id(&chat.provider_id)
                    .is_some_and(|provider| store.is_provider_models_refreshing(&provider.id))
            })
        };

        self.composer.update(cx, |composer, cx| {
            composer.set_models_refreshing(refreshing, cx);
        });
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
            chat.provider_kind,
            is_live,
            slots,
            plan_docked,
        )
        .with_chat_id(chat.chat_id.clone());

        if !slots.commands.is_empty() {
            self.workspace_commands_cache.borrow_mut().insert(
                (chat.provider_id.clone(), chat.workspace_id.clone()),
                slots.commands.clone(),
            );
        } else if !is_live
            && let Some(cached_commands) = self
                .workspace_commands_cache
                .borrow()
                .get(&(chat.provider_id.clone(), chat.workspace_id.clone()))
                .cloned()
        {
            state.commands = cached_commands;
        }

        let store = self.store.read(cx);
        let bridge = store.runtime();

        if let Some(provider) = store.provider_by_id(&chat.provider_id) {
            state.models_refreshing = store.is_provider_models_refreshing(&provider.id);

            let discovered_models = store.provider_models(&provider.id);

            let mut effective_options = if !slots.config_options.is_empty() {
                if is_live {
                    bridge
                        .cache_provider_option_template(&provider.id, slots.config_options.clone());
                }

                apply_provider_model_curation(
                    slots.config_options.clone(),
                    provider,
                    discovered_models,
                )
            } else {
                let template = bridge.provider_option_template(&provider.id);

                build_prestart_config_options(
                    provider,
                    discovered_models,
                    template.as_deref(),
                    chat.last_mode_id.as_deref(),
                    chat.last_model_id.as_deref(),
                    chat.last_thought_level.as_deref(),
                )
            };

            if let Some(pending) = bridge.pending_chat_options(&chat.chat_id) {
                let sticky_guard = bridge.thought_level_memory().lock();

                effective_options = apply_pending_option_overlay(
                    &effective_options,
                    &pending,
                    provider,
                    discovered_models,
                    Some(&sticky_guard),
                );
            }

            state.config_options = effective_options;
        }

        let chat_state = self.chat_states.get(&chat.chat_id);
        let is_reconnecting = chat_state.is_some_and(|s| s.reconnecting_auth);
        let auth_override = chat_state.and_then(|s| s.auth_override.as_ref());

        if is_reconnecting {
            state.phase = ChatPhase::AuthRequired;

            if state.last_error.is_none()
                && let Some(override_info) = auth_override
            {
                state.last_error = Some(override_info.error_message.clone());
            }
        } else if let Some(override_info) = auth_override
            && state.phase != ChatPhase::AuthRequired
        {
            state.phase = ChatPhase::AuthRequired;
            state.last_error = Some(override_info.error_message.clone());
        }

        state.auth_reconnecting = is_reconnecting;

        state.has_auth_retry_prompt =
            auth_override.is_some_and(|override_info| override_info.retry_prompt.is_some());

        state
    }

    fn sync_composer_for_active_chat(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };

        let Some(entry) = self.cached_views.get(&chat.chat_id) else {
            return;
        };

        let (slots, plan_docked) = {
            let pane_ref = entry.pane.read(cx);

            (pane_ref.slots().clone(), pane_ref.is_plan_docked())
        };

        let is_live = self.store.read(cx).runtime().is_chat_live(&chat.chat_id);
        let next_state = self.build_composer_session_state(&chat, is_live, &slots, plan_docked, cx);

        self.composer.update(cx, |composer, cx| {
            composer.sync_session(next_state, cx);
        });
    }

    fn active_chat_effective_phase(&self, chat: &ChatSummary, cx: &App) -> ChatPhase {
        let slot_phase = self
            .cached_views
            .get(&chat.chat_id)
            .map(|entry| entry.pane.read(cx).slots().phase);

        match slot_phase {
            Some(phase) if phase.is_working() => phase,
            _ if chat.phase.is_working() => chat.phase,
            Some(phase) => phase,
            None => chat.phase,
        }
    }

    fn prune_cached_views(&mut self, cx: &mut Context<Self>) {
        let mut evicted_view_owners = Vec::new();

        {
            let store = self.store.read(cx);
            let bg_lru = store.background_views();
            let chats = store.chats();

            self.cached_views.retain(|chat_id, entry| {
                let still_open = chats
                    .iter()
                    .find(|chat| &chat.chat_id == chat_id)
                    .is_some_and(|chat| !chat.hibernated);

                let keep = still_open && bg_lru.contains(chat_id);

                if !keep {
                    evicted_view_owners.push(entry.pane.entity_id());
                }

                keep
            });

            self.chat_states.retain(|chat_id, _| {
                chats
                    .iter()
                    .any(|chat| &chat.chat_id == chat_id && !chat.hibernated)
            });

            if let Some((sheet_chat_id, _, _)) = &self.subagent_sheet
                && !chats
                    .iter()
                    .any(|chat| &chat.chat_id == sheet_chat_id && !chat.hibernated)
            {
                self.subagent_sheet = None;
            }
        }

        for owner_id in evicted_view_owners {
            release_owner_html_previews(owner_id, cx);
        }
    }

    fn chat_state_mut(&mut self, chat_id: &ChatId) -> &mut ChatWorkspaceState {
        self.chat_states.entry(chat_id.clone()).or_default()
    }

    fn prune_chat_state_if_empty(&mut self, chat_id: &ChatId) {
        if self
            .chat_states
            .get(chat_id)
            .is_some_and(ChatWorkspaceState::is_empty)
        {
            self.chat_states.remove(chat_id);
        }
    }

    fn terminal_pending_mut(&mut self, terminal_id: &TerminalId) -> &mut TerminalPendingState {
        self.terminal_pending
            .entry(terminal_id.clone())
            .or_default()
    }

    fn prune_terminal_pending_if_empty(&mut self, terminal_id: &TerminalId) {
        if self
            .terminal_pending
            .get(terminal_id)
            .is_some_and(TerminalPendingState::is_empty)
        {
            self.terminal_pending.remove(terminal_id);
        }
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
            .map(|chat| chat.chat_id.clone())
            .collect();

        self.composer.update(cx, |composer, _| {
            composer.retain_drafts(&open_ids);
        });
    }

    fn resolve_fork_banner_info(&self, chat: &ChatSummary) -> Option<ForkBannerInfo> {
        let parent_chat_id = chat.parent_chat_id.clone()?;

        Some(ForkBannerInfo {
            parent_chat_id,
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

        let workspace_name = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| ws.name.clone())
            .unwrap_or_else(|| chat.cwd.clone());

        let workspace_root = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| SharedString::from(ws.root_path.clone()))
            .or_else(|| {
                (!chat.cwd.trim().is_empty()).then(|| SharedString::from(chat.cwd.clone()))
            });

        let window_handle = self.window_handle;
        let window_visible = self.window_visible;
        let display_refresh_interval = self.display_refresh_interval;
        let frame_rate_limit = self.last_slice.frame_rate_limit;
        let auto_load_external_images = self.last_slice.auto_load_external_images;

        let (pane, pane_sub) = if let Some(existing) = self.cached_views.remove(&chat_id) {
            existing.pane.update(cx, |pane, cx| {
                pane.set_workspace_root(workspace_root.clone());
                pane.set_fork_info(fork_info.clone(), cx);
                pane.set_render_window(Some(window_handle));
                pane.set_display_refresh_interval(display_refresh_interval);
                pane.set_frame_rate_limit(frame_rate_limit, cx);
                pane.set_auto_load_external_images(auto_load_external_images, cx);
                pane.set_window_visible(window_visible, cx);
            });

            (existing.pane, existing._pane_sub)
        } else {
            let image_loader = bridge.image_byte_loader(cx);
            let html_loader = bridge.html_document_loader();

            let pane = cx.new(|cx| {
                let mut view = ChatView::new(chat_id.clone(), workspace_name, chat_width, cx);

                view.set_side_chat_action_enabled(true);
                view.set_workspace_root(workspace_root.clone());
                view.set_fork_info(fork_info.clone(), cx);
                view.set_image_loader(image_loader);
                view.set_html_loader(html_loader);
                view.set_render_window(Some(window_handle));
                view.set_display_refresh_interval(display_refresh_interval);
                view.set_frame_rate_limit(frame_rate_limit, cx);
                view.set_auto_load_external_images(auto_load_external_images, cx);
                view.set_window_visible(window_visible, cx);

                view
            });

            let sub = cx.subscribe(&pane, |this, _pane, event, cx| {
                this.handle_chat_view_event(event, cx);
            });

            (pane, sub)
        };

        let pane_weak = pane.downgrade();
        let attach_bridge = bridge.clone();
        let attach_chat_id = chat_id.clone();
        let attach_fut = bridge.attach_chat(&chat_id, DEFAULT_HISTORY_TAIL_SIZE, cx);

        let attach_task = cx.spawn(async move |this, cx| {
            let attached = attach_fut.await;

            let _ = this.update(cx, |this, cx| {
                let Some(pane) = pane_weak.upgrade() else {
                    return;
                };

                let still_matches = this
                    .cached_views
                    .get(&attach_chat_id)
                    .is_some_and(|entry| entry.pane == pane);

                if !still_matches {
                    return;
                }

                match attached {
                    Ok(AttachedChat::Live {
                        prepared_snapshot,
                        patches_rx,
                    }) => {
                        let snap = prepared_snapshot.snapshot();
                        let has_unloaded_history = snap.cursor.start_index > 0;
                        let title = snap.slots.title.clone();

                        let existing_has_content = {
                            let pane_ref = pane.read(cx);

                            pane_ref.cursor().revision > 0 || !pane_ref.items().is_empty()
                        };

                        let incoming_is_empty = snap.cursor.revision == 0 && snap.items.is_empty();

                        if !(existing_has_content && incoming_is_empty) {
                            pane.update(cx, |pane, cx| {
                                pane.apply_preparsed_snapshot(prepared_snapshot, cx);
                            });
                        }

                        let patch_task = this.spawn_patch_pump(
                            attach_chat_id.clone(),
                            pane.clone(),
                            patches_rx,
                            cx,
                        );

                        let snapshot_activity_at_ms = pane.read(cx).latest_activity_at_ms();

                        if let Some(entry) = this.cached_views.get_mut(&attach_chat_id) {
                            entry.attached_live = true;
                            entry._patch_task = Some(patch_task);
                        }

                        if has_unloaded_history {
                            this.spawn_outline_load(
                                attach_bridge.clone(),
                                attach_chat_id.clone(),
                                pane.downgrade(),
                                cx,
                            );
                        }

                        this.sync_attached_chat_metadata(
                            &attach_chat_id,
                            Some(title),
                            snapshot_activity_at_ms,
                            cx,
                        );
                    }
                    Err(err) => {
                        this.overlays.toast_err(
                            "Failed to load conversation",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    }
                }
            });
        });

        self.cached_views.insert(
            chat_id,
            CachedChatEntry {
                pane,
                attached_live: false,
                _pane_sub: pane_sub,
                _attach_task: Some(attach_task),
                _patch_task: None,
            },
        );
    }

    fn spawn_outline_load(
        &self,
        bridge: AppRuntime,
        chat_id: ChatId,
        pane_weak: gpui::WeakEntity<ChatView>,
        cx: &mut Context<Self>,
    ) {
        let outline_fut = bridge.outline(&chat_id, cx);

        cx.spawn(async move |_this, cx| {
            if let Ok(outline) = outline_fut.await {
                let _ = pane_weak.update(cx, |pane, cx| {
                    pane.set_outline_entries(outline.entries, cx);
                });
            }
        })
        .detach();
    }

    fn sync_attached_chat_metadata(
        &self,
        chat_id: &ChatId,
        snapshot_title: Option<String>,
        snapshot_activity_at_ms: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let sync_title = snapshot_title.filter(|title| !title.trim().is_empty());

        if sync_title.is_some() || snapshot_activity_at_ms.is_some() {
            self.store.update(cx, |store, cx| {
                if let Some(title) = sync_title {
                    store.sync_chat_title(chat_id, title, cx);
                }

                if let Some(updated_at_ms) = snapshot_activity_at_ms {
                    store.sync_chat_updated_at(chat_id, updated_at_ms, cx);
                }
            });
        }
    }

    fn spawn_patch_pump(
        &self,
        chat_id: ChatId,
        pane: Entity<ChatView>,
        mut patches_rx: broadcast::Receiver<ChatPatch>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let pane_weak = pane.downgrade();

        cx.spawn(async move |this, cx| {
            loop {
                match patches_rx.recv().await {
                    Ok(first) => {
                        let mut batch = vec![first];
                        let mut lagged = false;

                        loop {
                            match patches_rx.try_recv() {
                                Ok(next) => batch.push(next),
                                Err(TryRecvError::Empty) | Err(TryRecvError::Closed) => break,
                                Err(TryRecvError::Lagged(_)) => {
                                    lagged = true;

                                    break;
                                }
                            }
                        }

                        let apply_res =
                            pane_weak.update(cx, |pane, cx| pane.apply_patches_batch(&batch, cx));

                        let Ok(summary) = apply_res else {
                            break;
                        };

                        if lagged || summary.revision_gap {
                            let _ = this.update(cx, |this, cx| {
                                this.recover_chat_stream(&chat_id, cx);
                            });
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let _ = this.update(cx, |this, cx| {
                            this.recover_chat_stream(&chat_id, cx);
                        });
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        })
    }

    fn recover_chat_stream(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let Some(entry) = self.cached_views.get(chat_id) else {
            return;
        };

        let pane = entry.pane.clone();
        let revision = pane.read(cx).cursor().revision;
        let bridge = self.store.read(cx).runtime().clone();
        let target_chat_id = chat_id.clone();
        let pane_weak = pane.downgrade();

        let recover_fut =
            bridge.recover_chat_stream(&target_chat_id, revision, DEFAULT_HISTORY_TAIL_SIZE, cx);

        let recover_task = cx.spawn(async move |this, cx| {
            let Ok(recovered) = recover_fut.await else {
                return;
            };

            let _ = this.update(cx, |this, cx| {
                let Some(pane) = pane_weak.upgrade() else {
                    return;
                };

                let still_matches = this
                    .cached_views
                    .get(&target_chat_id)
                    .is_some_and(|entry| entry.pane == pane);

                if !still_matches {
                    return;
                }

                match recovered {
                    RecoveredChatStream::Patches(missed) => {
                        pane.update(cx, |pane, cx| {
                            pane.apply_patches_batch(&missed, cx);
                        });
                    }
                    RecoveredChatStream::Snapshot(attached) => {
                        let AttachedChat::Live {
                            prepared_snapshot,
                            patches_rx,
                        } = *attached;

                        pane.update(cx, |pane, cx| {
                            pane.apply_preparsed_snapshot(prepared_snapshot, cx);
                        });

                        let task =
                            this.spawn_patch_pump(target_chat_id.clone(), pane, patches_rx, cx);

                        if let Some(entry) = this.cached_views.get_mut(&target_chat_id) {
                            entry.attached_live = true;
                            entry._patch_task = Some(task);
                        }
                    }
                }
            });
        });

        if let Some(entry) = self.cached_views.get_mut(chat_id) {
            entry._attach_task = Some(recover_task);
        }
    }

    fn resolve_diff_path(&self, raw_path: &str) -> PathBuf {
        let candidate = local_path_to_native_path_buf(raw_path);

        if candidate.is_absolute() {
            return candidate;
        }

        if let Some(chat) = self.last_slice.active_chat.as_ref()
            && !chat.cwd.trim().is_empty()
        {
            return local_path_to_native_path_buf(&chat.cwd).join(&candidate);
        }

        if let Some(workspace) = self.last_slice.active_workspace.as_ref() {
            return local_path_to_native_path_buf(&workspace.root_path).join(&candidate);
        }

        candidate
    }

    fn render_active_chat(
        &self,
        chat: &ChatSummary,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chat_view = self
            .cached_views
            .get(&chat.chat_id)
            .map(|entry| entry.pane.clone());

        let mut chat_column = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden();

        if self.last_slice.monitor_external_session_changes
            && let Some(sync) = self.last_slice.active_chat_external_sync.as_ref()
            && sync.chat_id == chat.chat_id
            && sync.status == ExternalChatSyncState::Modified
        {
            let reloading = self
                .chat_states
                .get(&sync.chat_id)
                .is_some_and(|s| s.reloading_external);

            let entity_dismiss = cx.entity().clone();
            let entity_reload = cx.entity().clone();

            chat_column = chat_column.child(render_external_sync_banner(
                sync,
                reloading,
                ExternalSyncBannerHandlers {
                    on_dismiss: Rc::new(move |chat_id, _window, cx| {
                        entity_dismiss.update(cx, |this, cx| {
                            this.dismiss_external_sync(chat_id, cx);
                        });
                    }),
                    on_reload: Rc::new(move |chat_id, _window, cx| {
                        entity_reload.update(cx, |this, cx| {
                            this.reload_external_chat(chat_id, cx);
                        });
                    }),
                },
                cx,
            ));
        }

        if let Some(pane) = chat_view {
            let stage = self
                .chat_host
                .render_stage(pane, Some(self.minimap.clone()));

            chat_column = chat_column.child(stage);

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

        let max_height = (f32::from(window.bounds().size.height) * 0.70)
            .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, 900.0);

        let drawer_height = (self.last_slice.terminal_drawer_height as f32)
            .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, max_height);

        let store_resize = self.store.clone();
        let store_resize_end = self.store.clone();
        let drawer_pane = self.terminal_drawer_pane.clone();

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .child(chat_column)
            .child(
                CollapsiblePane::new("workspace-terminal-drawer", PaneEdge::Bottom)
                    .open(self.terminal_drawer_open)
                    .size(px(drawer_height))
                    .animate(self.animate_terminal_drawer)
                    .debug_selector("terminal-drawer-animated-wrapper")
                    .resizable(
                        ResizableSplit::vertical(
                            "terminal-drawer-split",
                            drawer_height,
                            MIN_TERMINAL_DRAWER_HEIGHT as f32,
                            max_height,
                            DEFAULT_TERMINAL_DRAWER_HEIGHT as f32,
                        )
                        .on_resize(move |next_height, _window, cx| {
                            store_resize.update(cx, |store, cx| {
                                store.set_terminal_drawer_height_live(
                                    next_height.round() as u32,
                                    cx,
                                );
                            });
                        })
                        .on_resize_end(move |final_height, _window, cx| {
                            store_resize_end.update(cx, |store, cx| {
                                store.set_terminal_drawer_height(final_height.round() as u32, cx);
                            });
                        }),
                    )
                    // TerminalDrawerPane owns internal PaneSlots, so mount via uncached `.child`
                    // to keep PaneSlot boundaries flat (non-nested).
                    .child(move |_| drawer_pane.into_any_element()),
            )
    }

    pub(super) fn clear_running_items_tray(&mut self, cx: &mut Context<Self>) {
        let was_visible = self.running_items_tray.read(cx).has_items();

        self.running_items_tray.update(cx, |tray, cx| {
            tray.clear(cx);
        });

        if was_visible {
            cx.notify();
        }
    }

    pub(super) fn sync_running_items_tray(
        &mut self,
        chat_id: &ChatId,
        slots: &ViewSlots,
        subagents_docked: bool,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) {
        let was_visible = self.running_items_tray.read(cx).has_items();

        self.running_items_tray.update(cx, |tray, cx| {
            tray.sync_from_slots(chat_id, slots, subagents_docked, chat_width, cx);
        });

        let is_visible = self.running_items_tray.read(cx).has_items();

        if was_visible != is_visible {
            cx.notify();
        }
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let show_right_panel = self.right_panel_open && self.last_slice.active_terminal.is_none();
        let right_panel_maximized = show_right_panel && self.right_panel_maximized;

        if right_panel_maximized {
            return div()
                .relative()
                .flex()
                .flex_row()
                .size_full()
                .pr(px(INSET_MARGIN))
                .bg(cx.theme().bg_frame)
                .child(PaneSlot::fill(self.right_sidebar.clone()))
                .child(self.trust_modal.clone());
        }

        let body = if let Some(term) = &self.last_slice.active_terminal {
            if term.hibernated {
                self.render_hibernated_terminal(term, self.last_slice.active_workspace.as_ref(), cx)
                    .into_any_element()
            } else {
                self.render_active_terminal(term, cx).into_any_element()
            }
        } else {
            match &self.last_slice.active_chat {
                None => self.render_welcome(cx).into_any_element(),
                Some(chat) if chat.hibernated => self
                    .render_hibernated(chat, self.last_slice.active_workspace.as_ref(), cx)
                    .into_any_element(),
                Some(chat) => self.render_active_chat(chat, window, cx).into_any_element(),
            }
        };

        let canvas_body = div()
            .relative()
            .size_full()
            .overflow_hidden()
            .child(body)
            .when_some(
                self.subagent_sheet
                    .as_ref()
                    .map(|(_, sheet, _)| sheet.clone()),
                |el, sheet| el.child(sheet),
            )
            .when_some(
                self.background_task_sheet
                    .as_ref()
                    .map(|(_, sheet, _)| sheet.clone()),
                |el, sheet| el.child(sheet),
            );

        let main_column = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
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

        let left_occupied = sidebar_occupied_width_px(sidebar_open, sidebar_width);
        let workspace_width = (f32::from(window.bounds().size.width) - left_occupied).max(0.0);

        let split_bounds =
            resolve_right_panel_split_bounds(workspace_width, INSET_MARGIN, INSET_MARGIN);

        let right_width = self.right_panel_sizing.resolve_width(split_bounds);
        let split_available = split_bounds.split_available;
        let default_width = split_bounds.default_width;

        let store_right_live = self.store.clone();
        let store_right_commit = self.store.clone();

        let right_sidebar_slot = CollapsiblePane::new("workspace-right-sidebar", PaneEdge::Right)
            .open(show_right_panel)
            .size(px(right_width))
            .animate(self.animate_right_panel)
            .debug_selector("right-sidebar-animated-wrapper")
            .resizable(
                ResizableSplit::horizontal(
                    "right-sidebar-split",
                    right_width,
                    split_bounds.min_width,
                    split_bounds.max_width,
                    default_width,
                )
                .with_thickness(px(INSET_MARGIN))
                .on_resize(move |next_width, _window, cx| {
                    if let Some(next_ratio) =
                        right_panel_width_to_ratio(next_width, split_available, default_width)
                    {
                        store_right_live.update(cx, |store, cx| {
                            store.set_right_panel_ratio_live(next_ratio, cx);
                        });
                    }
                })
                .on_resize_end(move |final_width, _window, cx| {
                    if let Some(final_ratio) =
                        right_panel_width_to_ratio(final_width, split_available, default_width)
                    {
                        store_right_commit.update(cx, |store, cx| {
                            store.commit_right_panel_ratio(final_ratio, Some(final_width), cx);
                        });
                    }
                }),
            )
            .pane(self.right_sidebar.clone());

        div()
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .pr(px(INSET_MARGIN))
            .bg(cx.theme().bg_frame)
            .child(main_column)
            .child(right_sidebar_slot)
            .child(self.trust_modal.clone())
    }
}

/// Returns `true` when `prev` and `next` differ only in non-structural runtime metadata
/// (chat `updated_at_ms` / `activity`, or non-hibernated terminal OSC `title` / `cwd` / `busy` /
/// grid size / `updated_at_ms`) that does not affect `WorkspaceView` layout or pane mounting.
fn active_content_non_structural_only(
    prev: &ActiveContentSlice,
    next: &ActiveContentSlice,
) -> bool {
    let mut normalized = next.clone();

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
        if let (Some(prev_t), Some(next_t)) = (prev_term, next_term.as_mut())
            && prev_t.id == next_t.id
            && !prev_t.hibernated
            && !next_t.hibernated
        {
            next_t.title = prev_t.title.clone();
            next_t.cwd = prev_t.cwd.clone();
            next_t.busy = prev_t.busy;
            next_t.cols = prev_t.cols;
            next_t.rows = prev_t.rows;
            next_t.updated_at_ms = prev_t.updated_at_ms;
        }
    };

    normalize_term(&prev.active_terminal, &mut normalized.active_terminal);
    normalize_term(&prev.active_chat_drawer, &mut normalized.active_chat_drawer);

    prev == &normalized
}

fn right_panel_width_to_ratio(width: f32, split_available: f32, default_width: f32) -> Option<f32> {
    if split_available <= 0.0 {
        return None;
    }

    if (width - default_width).abs() < 0.75 {
        Some(RIGHT_PANEL_DEFAULT_RATIO)
    } else {
        Some(width / split_available)
    }
}

fn slice_drawer_open(slice: &ActiveContentSlice) -> bool {
    slice
        .active_chat
        .as_ref()
        .is_some_and(|chat| !chat.hibernated)
        && slice
            .active_chat_drawer
            .as_ref()
            .is_some_and(|drawer| drawer.is_drawer_open() && !drawer.hibernated)
}
