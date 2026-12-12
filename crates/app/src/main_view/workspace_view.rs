//! Primary workspace surface inside the inset canvas: renders `WelcomeEmptyView`,
//! `HibernatedChatView`, or the active chat layout (`ChatView` + `ComposerView` + `StatusBar`)
//! mounted as flat parallel `PaneSlot` islands.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    Anchor, AnyElement, AnyWindowHandle, App, AppContext, ClickEvent, ClipboardItem, Context,
    Entity, FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, Pixels, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window, div, point, px,
};
use nmd_chat_ui::{
    BackgroundTaskOutputLoader, BackgroundTaskSheet, BackgroundTaskSheetEvent, ChatView,
    ChatViewEvent, ClientSlashCommand, ForkBannerInfo, MINIMAP_OVERLAY_WIDTH_PX, MinimapEvent,
    MinimapView, background_task_status_icon, flush_pending_image_gpu_drops,
    flush_pending_mermaid_gpu_drops, format_background_task_elapsed, format_subagent_elapsed,
    is_background_task_active, subagent_status_icon_for,
};
use nmd_i18n::{UiLocale, tr};
use nmd_protocol::chat::{
    ArtifactStatus, BackgroundTask, BackgroundTaskStatus, BlobRef, ChatPatch, ChatPhase,
    FileReference, PermissionOptionKind, PlanStepStatus, RewoundPromptDraft, SubagentStopOutcome,
    SubagentSummary, TranscriptItem, ViewSlots, is_client_mcp_approval_option_id,
    is_thought_level_option_id,
};
use nmd_protocol::id::{
    BackgroundTaskId, ChatId, SubagentId, TerminalId, TerminalProfileId, TranscriptItemId,
    WorkspaceId,
};
use nmd_protocol::path::{local_path_to_native_path_buf, parse_file_uri_to_local_path};
use nmd_protocol::provider::ProviderConfig;
use nmd_protocol::state::{
    CHAT_WIDTH_COMFORTABLE_PX, CHAT_WIDTH_WIDE_PX, ChatWidthPreference, StatusBarItemId,
};
use nmd_protocol::terminal::{
    DEFAULT_TERMINAL_DRAWER_HEIGHT, MIN_TERMINAL_DRAWER_HEIGHT, TerminalPreferencesPatch,
};
use nmd_protocol::trust::{
    RepoScriptApprovalMode, RepoScriptFileDigest, WorkspaceTrustPrepareResult,
};
use nmd_protocol::workspace::{
    ExternalChatSource, ExternalChatSyncState, ExternalChatSyncStatus, WorkspaceConfig,
};
use nmd_runtime::provider_ops::{
    apply_pending_option_overlay, apply_provider_model_curation, build_prestart_config_options,
};
use nmd_terminal::{
    LinkTarget, PtySize, SessionConfig, TerminalEvent, TerminalSession, find_terminal_profile,
    format_terminal_context_for_agent,
};
use nmd_terminal_ui::{
    TerminalActionLabels, TerminalConfig, TerminalPane, TerminalPaneEvent, TerminalTheme,
    WakeReceiver, WakeSignal, create_wake_hook, terminal_profile_icon,
};
use nmd_ui::{
    ActiveTheme, AnimatedDisclosureSet, AnimatedPresence, Badge, Button, Card, CollapsibleReveal,
    ContextMenuItem, Disableable, DotPulseSpinner, EdgeFadeMask, Icon, IconName, InsetCanvas,
    OVERLAY_PRIORITY_POPOVER, OverlayMotion, PaneSlot, PopoverMenu, ResizableSplit, ShimmerText,
    SplitDirection, SurfaceRim, TerminalCaretIndicator, Theme, ToastTone, UiSize, UiTone,
    render_rotating_chevron, tooltip_text,
};
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::sync::{broadcast, mpsc};
use tracing::warn;

use super::composer_view::{ComposerEvent, ComposerSessionState, ComposerView};
use super::status_bar::StatusBar;
use super::subagent_sheet::{SubagentSheet, SubagentSheetEvent, SubagentSheetInit};
use super::terminal_panes::{
    TerminalDrawerAction, TerminalDrawerPane, build_terminal_action_labels, build_terminal_config,
    build_terminal_theme, resolve_profile_for_terminal,
};
use super::{INSET_MARGIN, ShellOverlayState, TerminalControlCommand};
use crate::app_store::{
    ActiveContentSlice, AppStore, ChatActivitySummary, ChatSummary, TerminalRuntimeState,
    TerminalSummary, display_chat_title,
};
use crate::runtime_bridge::{AttachedChat, DEFAULT_HISTORY_TAIL_SIZE, HISTORY_PAGE_SIZE, now_ms};
use nmd_chat_ui::{TrustModalHandlers, WorkspaceTrustModalData, render_workspace_trust_modal};

const STATUS_BAR_SLOT_HEIGHT: f32 = 34.0;
const BUSY_GIT_BRANCH_POLL_INTERVAL: Duration = Duration::from_secs(6);
const EXTERNAL_SYNC_FOCUS_THROTTLE: Duration = Duration::from_secs(2);

struct CachedChatEntry {
    pane: Entity<ChatView>,
    attached_live: bool,
    _pane_sub: Subscription,
    _patch_task: Option<Task<()>>,
}

struct HostedTerminal {
    pane: Entity<TerminalPane>,
    profile_id: Option<TerminalProfileId>,
    workspace_id: WorkspaceId,
    _sub: Subscription,
}

#[derive(Clone)]
struct PendingAuthRetryPrompt {
    text: String,
    attachments: Vec<BlobRef>,
    references: Vec<FileReference>,
    steer: bool,
}

struct AuthRequiredOverride {
    error_message: String,
    retry_prompt: Option<PendingAuthRetryPrompt>,
}

struct PendingTrustCheck {
    generation: u64,
    optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    followups: Vec<PendingAuthRetryPrompt>,
    _task: Task<()>,
}

/// Pending workspace script trust confirmation paired with the deferred prompt submission.
#[derive(Clone)]
struct PendingTrustApproval {
    pub workspace: nmd_protocol::workspace::WorkspaceConfig,
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub provider: nmd_protocol::provider::ProviderConfig,
    pub text: String,
    pub attachments: Vec<BlobRef>,
    pub references: Vec<FileReference>,
    pub steer: bool,
    pub optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
    pub bundle_hash: String,
    pub previously_approved: bool,
    pub files: Vec<nmd_protocol::trust::InspectedRepoScriptFile>,
}

pub(crate) struct WorkspaceView {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    last_slice: ActiveContentSlice,
    minimap: Entity<MinimapView>,
    composer: Entity<ComposerView>,
    status_bar: Entity<StatusBar>,
    terminal_drawer_pane: Entity<TerminalDrawerPane>,
    minimap_jump_task: Option<Task<()>>,
    composer_height: Pixels,
    cached_views: HashMap<ChatId, CachedChatEntry>,
    hosted_terminals: HashMap<TerminalId, HostedTerminal>,
    terminal_spawn_errors: HashMap<TerminalId, String>,
    pending_terminal_paste: HashMap<TerminalId, String>,
    last_terminal_cmd_seq: u64,
    last_terminal_prefs_revision: u64,
    active_terminal_id: Option<TerminalId>,
    auth_overrides: HashMap<ChatId, AuthRequiredOverride>,
    reconnecting_auth_chats: HashSet<ChatId>,
    pending_trust_checks: HashMap<ChatId, PendingTrustCheck>,
    pending_trust_approvals: HashMap<ChatId, Task<()>>,
    next_trust_check_gen: u64,
    reloading_external_chats: HashSet<ChatId>,
    last_external_sync_check_at: Option<Instant>,
    active_chat_id: Option<ChatId>,
    open_subagent_by_chat: HashMap<ChatId, SubagentId>,
    subagent_sheet: Option<(ChatId, Entity<SubagentSheet>, Subscription)>,
    background_task_sheet: Option<(ChatId, Entity<BackgroundTaskSheet>, Subscription)>,
    running_panel_disclosure: AnimatedDisclosureSet,
    last_git_cwd: Option<String>,
    git_poll_task: Option<Task<()>>,
    window_handle: AnyWindowHandle,
    window_visible: bool,
    window_active: bool,
    display_refresh_interval: Option<Duration>,
    pending_trust: AnimatedPresence<PendingTrustApproval>,
    trust_selected_file_index: usize,
    render_count: Cell<usize>,
    #[cfg(test)]
    allow_local_pty_spawn: bool,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_slice = store.read(cx).active_content_slice();
        let last_terminal_prefs_revision = last_slice.terminal_prefs_revision;
        let window_handle = window.window_handle();
        let window_visible = window.is_visible();
        let window_active = window.is_window_active();
        let display_refresh_interval = window.refresh_interval(cx);
        let minimap = cx.new(MinimapView::new);
        let composer = cx.new(|cx| ComposerView::new(store.clone(), window, cx));
        let status_bar = cx.new(|cx| StatusBar::new(store.clone(), window_visible, cx));
        let terminal_drawer_pane = cx.new(TerminalDrawerPane::new);
        let composer_height = composer.read(cx).desired_height(cx);

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).active_content_slice();

            if this.last_slice != next {
                let frame_rate_changed = this.last_slice.frame_rate_limit != next.frame_rate_limit;

                let monitoring_enabled_now = !this.last_slice.monitor_external_session_changes
                    && next.monitor_external_session_changes;

                let terminal_prefs_changed =
                    this.last_terminal_prefs_revision != next.terminal_prefs_revision;

                let frame_rate_only = frame_rate_changed && {
                    let mut normalized = next.clone();

                    normalized.frame_rate_limit = this.last_slice.frame_rate_limit;

                    this.last_slice == normalized
                };

                let terminal_prefs_only = terminal_prefs_changed && {
                    let mut normalized = next.clone();

                    normalized.terminal_prefs_revision = this.last_slice.terminal_prefs_revision;

                    this.last_slice == normalized
                };

                let active_chat_updated_at_only =
                    match (&this.last_slice.active_chat, &next.active_chat) {
                        (Some(prev_chat), Some(next_chat))
                            if prev_chat.updated_at_ms != next_chat.updated_at_ms =>
                        {
                            let mut normalized = next.clone();

                            if let Some(chat) = normalized.active_chat.as_mut() {
                                chat.updated_at_ms = prev_chat.updated_at_ms;
                            }

                            this.last_slice == normalized
                        }
                        _ => false,
                    };

                this.last_slice = next;

                if frame_rate_changed {
                    this.propagate_frame_rate_limit(cx);
                }

                if terminal_prefs_changed {
                    this.last_terminal_prefs_revision = this.last_slice.terminal_prefs_revision;

                    this.propagate_terminal_preferences(cx);
                }

                if !frame_rate_only && !terminal_prefs_only && !active_chat_updated_at_only {
                    this.sync_active_chat(cx);
                    this.sync_active_terminals(cx);

                    if monitoring_enabled_now {
                        this.check_external_sync_in_background(true, cx);
                    }

                    cx.notify();
                } else {
                    this.prune_hosted_terminals(cx);
                }
            } else {
                this.prune_composer_drafts(cx);
                this.prune_hosted_terminals(cx);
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
            last_slice,
            minimap,
            composer,
            status_bar,
            terminal_drawer_pane,
            minimap_jump_task: None,
            composer_height,
            cached_views: HashMap::new(),
            hosted_terminals: HashMap::new(),
            terminal_spawn_errors: HashMap::new(),
            pending_terminal_paste: HashMap::new(),
            last_terminal_cmd_seq: 0,
            last_terminal_prefs_revision,
            active_terminal_id: None,
            auth_overrides: HashMap::new(),
            reconnecting_auth_chats: HashSet::new(),
            pending_trust_checks: HashMap::new(),
            pending_trust_approvals: HashMap::new(),
            next_trust_check_gen: 0,
            reloading_external_chats: HashSet::new(),
            last_external_sync_check_at: None,
            active_chat_id: None,
            open_subagent_by_chat: HashMap::new(),
            subagent_sheet: None,
            background_task_sheet: None,
            running_panel_disclosure: AnimatedDisclosureSet::new(),
            last_git_cwd: None,
            git_poll_task: None,
            window_handle,
            window_visible,
            window_active,
            display_refresh_interval,
            pending_trust: AnimatedPresence::closed(),
            trust_selected_file_index: 0,
            render_count: Cell::new(0),
            #[cfg(test)]
            allow_local_pty_spawn: false,
            _subscriptions: vec![
                store_sub,
                minimap_sub,
                composer_sub,
                drawer_sub,
                overlays_sub,
                theme_sub,
                locale_sub,
            ],
        };

        pane.sync_active_chat(cx);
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

    pub fn set_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.window_active == active {
            return;
        }

        self.window_active = active;

        if active && self.window_visible {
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

    fn should_focus_composer(&self, cx: &App) -> bool {
        self.active_chat_id.is_some()
            && self.subagent_sheet.is_none()
            && !self.pending_trust.is_open()
            && !self.overlays.read(cx).has_blocking_modal()
    }

    fn schedule_focus_composer(&self, cx: &mut Context<Self>) {
        let weak_self = cx.weak_entity();
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let Some(this) = weak_self.upgrade() else {
                return;
            };

            let focus_handle = {
                let view = this.read(cx);

                if !view.should_focus_composer(cx) {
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
        self.pending_trust.is_open()
    }

    pub(crate) fn handle_question_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.subagent_sheet.is_some() {
            if event.keystroke.key == "escape" {
                self.close_subagent_sheet(true, true, cx);

                return true;
            }

            return false;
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
        events: mpsc::UnboundedReceiver<TerminalEvent>,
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

    fn sync_active_chat(&mut self, cx: &mut Context<Self>) {
        self.prune_cached_views(cx);

        let Some(chat) = self.last_slice.active_chat.clone() else {
            self.active_chat_id = None;
            self.last_git_cwd = None;
            self.minimap_jump_task = None;

            self.close_subagent_sheet(false, false, cx);

            self.overlays.update(cx, |overlays, cx| {
                overlays.dismiss_cache_expired_confirm_if_chat_mismatch(None, cx);
            });

            self.minimap.update(cx, |minimap, cx| {
                minimap.clear(cx);
            });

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

            return;
        };

        if chat.hibernated {
            self.active_chat_id = None;
            self.minimap_jump_task = None;
            self.git_poll_task = None;

            self.close_subagent_sheet(false, false, cx);

            self.overlays.update(cx, |overlays, cx| {
                overlays.dismiss_cache_expired_confirm_if_chat_mismatch(None, cx);
            });

            self.minimap.update(cx, |minimap, cx| {
                minimap.clear(cx);
            });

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

        self.overlays.update(cx, |overlays, cx| {
            overlays.dismiss_cache_expired_confirm_if_chat_mismatch(Some(&chat_id), cx);
        });

        let runtime_ready = self.last_slice.runtime_ready;
        let chat_width = self.last_slice.chat_width;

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
                pane.set_fork_info(fork_info, cx);
            });

            let (composer_state, metrics, phase, minimap_state) = {
                let pane_ref = pane.read(cx);
                let slots = pane_ref.slots();
                let is_live = self.store.read(cx).bridge().is_chat_live(&chat_id);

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
                )
            };

            let has_workspace = self.last_slice.active_workspace.is_some();

            self.minimap.update(cx, |minimap, cx| {
                minimap.sync_state(minimap_state, cx);
            });

            self.composer.update(cx, |composer, cx| {
                composer.sync_session(composer_state, cx);
            });

            self.prune_composer_drafts(cx);

            self.status_bar.update(cx, |bar, cx| {
                bar.set_has_workspace(has_workspace, cx);
                bar.set_phase(phase, cx);
                bar.set_metrics(metrics, cx);
            });

            if chat_switched {
                self.schedule_focus_composer(cx);
                self.check_external_sync_in_background(true, cx);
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
                .read(cx)
                .bridge()
                .take_pending_warm_chat(&chat_id)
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
                store.bridge().clone(),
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
                trust_bridge.prepare_workspace_trust(&workspace, &trust_provider, auto_pre_trust)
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

                    if !still_open_and_awake || this.store.read(cx).bridge().is_chat_live(&chat_id)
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
        let bridge = self.store.read(cx).bridge().clone();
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
                            let existing_retry = this
                                .auth_overrides
                                .get(&target_chat_id)
                                .and_then(|entry| entry.retry_prompt.clone());

                            this.auth_overrides.insert(
                                target_chat_id.clone(),
                                AuthRequiredOverride {
                                    error_message: err.message,
                                    retry_prompt: existing_retry,
                                },
                            );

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
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    "Failed to close tab",
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            });
        }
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

        let store = self.store.read(cx);
        let bridge = store.bridge();

        if !slots.commands.is_empty() {
            bridge.cache_workspace_commands(
                &chat.provider_id,
                &chat.workspace_id,
                slots.commands.clone(),
            );
        } else if !is_live
            && let Some(cached_commands) =
                bridge.cached_workspace_commands(&chat.provider_id, &chat.workspace_id)
        {
            state.commands = cached_commands;
        }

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

        let is_reconnecting = self.reconnecting_auth_chats.contains(&chat.chat_id);
        let auth_override = self.auth_overrides.get(&chat.chat_id);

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

        let is_live = self.store.read(cx).bridge().is_chat_live(&chat.chat_id);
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
        let pruned = {
            let store = self.store.read(cx);
            let bg_lru = store.background_views();
            let chats = store.chats();
            let before = self.cached_views.len();

            self.cached_views.retain(|chat_id, _| {
                let still_open = chats
                    .iter()
                    .find(|chat| &chat.chat_id == chat_id)
                    .is_some_and(|chat| !chat.hibernated);

                still_open && bg_lru.contains(chat_id)
            });

            self.auth_overrides.retain(|chat_id, _| {
                chats
                    .iter()
                    .any(|chat| &chat.chat_id == chat_id && !chat.hibernated)
            });

            self.reconnecting_auth_chats.retain(|chat_id| {
                chats
                    .iter()
                    .any(|chat| &chat.chat_id == chat_id && !chat.hibernated)
            });

            self.pending_trust_checks.retain(|chat_id, _| {
                chats
                    .iter()
                    .any(|chat| &chat.chat_id == chat_id && !chat.hibernated)
            });

            self.pending_trust_approvals.retain(|chat_id, _| {
                chats
                    .iter()
                    .any(|chat| &chat.chat_id == chat_id && !chat.hibernated)
            });

            self.open_subagent_by_chat.retain(|chat_id, _| {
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

            self.cached_views.len() < before
        };

        if pruned {
            flush_pending_image_gpu_drops(cx);
            flush_pending_mermaid_gpu_drops(cx);
        }
    }

    fn prune_composer_drafts(&self, cx: &mut Context<Self>) {
        if self.composer.read(cx).saved_draft_count() == 0 {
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
        let bridge = self.store.read(cx).bridge().clone();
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

        let (pane, pane_sub) = if let Some(existing) = self.cached_views.remove(&chat_id) {
            existing.pane.update(cx, |pane, cx| {
                pane.set_workspace_root(workspace_root.clone());
                pane.set_fork_info(fork_info.clone(), cx);
                pane.set_render_window(Some(window_handle));
                pane.set_display_refresh_interval(display_refresh_interval);
                pane.set_frame_rate_limit(frame_rate_limit, cx);
                pane.set_window_visible(window_visible, cx);
            });

            (existing.pane, existing._pane_sub)
        } else {
            let image_loader = bridge.image_byte_loader();

            let pane = cx.new(|cx| {
                let mut view = ChatView::new(chat_id.clone(), workspace_name, chat_width, cx);

                view.set_workspace_root(workspace_root.clone());
                view.set_fork_info(fork_info.clone(), cx);
                view.set_image_loader(image_loader);
                view.set_render_window(Some(window_handle));
                view.set_display_refresh_interval(display_refresh_interval);
                view.set_frame_rate_limit(frame_rate_limit, cx);
                view.set_window_visible(window_visible, cx);

                view
            });

            let sub = cx.subscribe(&pane, |this, _pane, event, cx| {
                this.handle_chat_view_event(event, cx);
            });

            (pane, sub)
        };

        let attached = bridge.attach_chat(&chat_id, DEFAULT_HISTORY_TAIL_SIZE);

        let (attached_live, patch_task, needs_outline, snapshot_title) = match attached {
            Ok(AttachedChat::Live {
                snapshot,
                patches_rx,
            }) => {
                let has_unloaded_history = snapshot.cursor.start_index > 0;
                let title = snapshot.slots.title.clone();

                pane.update(cx, |pane, cx| {
                    pane.apply_snapshot(snapshot, cx);
                });

                let task = self.spawn_patch_pump(chat_id.clone(), pane.clone(), patches_rx, cx);

                (true, Some(task), has_unloaded_history, Some(title))
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        "Failed to load conversation",
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });

                (false, None, false, None)
            }
        };

        if needs_outline {
            let outline_bridge = bridge.clone();
            let outline_chat = chat_id.clone();
            let pane_weak = pane.downgrade();
            let bg_task = cx.background_spawn(async move { outline_bridge.outline(&outline_chat) });

            cx.spawn(async move |_this, cx| {
                if let Ok(outline) = bg_task.await {
                    let _ = pane_weak.update(cx, |pane, cx| {
                        pane.set_outline_entries(outline.entries, cx);
                    });
                }
            })
            .detach();
        }

        let snapshot_activity_at_ms = pane.read(cx).latest_activity_at_ms();

        self.cached_views.insert(
            chat_id.clone(),
            CachedChatEntry {
                pane,
                attached_live,
                _pane_sub: pane_sub,
                _patch_task: patch_task,
            },
        );

        let sync_title = snapshot_title.filter(|title| !title.trim().is_empty());

        if sync_title.is_some() || snapshot_activity_at_ms.is_some() {
            self.store.update(cx, |store, cx| {
                if let Some(title) = sync_title {
                    store.sync_chat_title(&chat_id, title, cx);
                }

                if let Some(updated_at_ms) = snapshot_activity_at_ms {
                    store.sync_chat_updated_at(&chat_id, updated_at_ms, cx);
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
        let bridge = self.store.read(cx).bridge().clone();

        if let Some(missed) = bridge.patches_since(chat_id, revision)
            && !missed.is_empty()
        {
            pane.update(cx, |pane, cx| {
                pane.apply_patches_batch(&missed, cx);
            });

            return;
        }

        if let Ok(AttachedChat::Live {
            snapshot,
            patches_rx,
        }) = bridge.attach_chat(chat_id, DEFAULT_HISTORY_TAIL_SIZE)
        {
            pane.update(cx, |pane, cx| {
                pane.apply_snapshot(snapshot, cx);
            });

            let task = self.spawn_patch_pump(chat_id.clone(), pane, patches_rx, cx);

            if let Some(entry) = self.cached_views.get_mut(chat_id) {
                entry.attached_live = true;
                entry._patch_task = Some(task);
            }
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

    fn handle_chat_view_event(&mut self, event: &ChatViewEvent, cx: &mut Context<Self>) {
        match event {
            ChatViewEvent::CopyText(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(ToastTone::Success, tr!(cx, "chat.copied"), None, cx);
                });
            }
            ChatViewEvent::QuoteSelection(text) => {
                let text = text.clone();
                let composer = self.composer.clone();
                let overlays = self.overlays.clone();

                let inserted = composer.update(cx, |composer, cx| {
                    composer.insert_quote(text.as_ref(), None, cx)
                });

                if inserted {
                    let focus_handle = composer.read(cx).input_focus_handle(cx);

                    cx.defer(move |cx| {
                        if let Some(handle) = cx
                            .active_window()
                            .or_else(|| cx.windows().into_iter().next())
                        {
                            let _ = handle.update(cx, |_root, window, cx| {
                                window.notify_text_input_changed(&focus_handle);
                                window.focus(&focus_handle, cx);
                            });
                        }
                    });

                    overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "chat.quoted_to_input"),
                            None,
                            cx,
                        );
                    });
                }
            }
            ChatViewEvent::AddFileReference(raw_path) => {
                let Some(workspace) = self.last_slice.active_workspace.clone() else {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Warning,
                            tr!(cx, "chat.reference_not_found"),
                            None,
                            cx,
                        );
                    });

                    return;
                };

                let bridge = self.store.read(cx).bridge().clone();
                let composer = self.composer.clone();
                let overlays = self.overlays.clone();
                let raw_path = raw_path.to_string();

                bridge.resolve_workspace_file_ref(workspace, raw_path, cx, move |resolved, cx| {
                    let Some(file_ref) = resolved else {
                        overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Warning,
                                tr!(cx, "chat.reference_not_found"),
                                None,
                                cx,
                            );
                        });

                        return;
                    };

                    let rel_path = file_ref.relative_path.clone();

                    let win_handle = cx.update(|cx| {
                        cx.active_window()
                            .or_else(|| cx.windows().into_iter().next())
                    });

                    let added = if let Some(handle) = win_handle {
                        handle
                            .update(cx, |_root, window, cx| {
                                composer.update(cx, |composer, cx| {
                                    composer.add_file_reference(file_ref, Some(window), cx)
                                })
                            })
                            .unwrap_or(false)
                    } else {
                        composer.update(cx, |composer, cx| {
                            composer.add_file_reference(file_ref, None, cx)
                        })
                    };

                    overlays.update(cx, |overlays, cx| {
                        if added {
                            let title = tr!(cx, "chat.added_reference", path = rel_path.as_str());

                            overlays.push_toast(ToastTone::Success, title, None, cx);
                        } else {
                            overlays.push_toast(
                                ToastTone::Info,
                                tr!(cx, "chat.reference_exists"),
                                None,
                                cx,
                            );
                        }
                    });
                });
            }
            ChatViewEvent::OpenUrl(url) => {
                cx.open_url(url.as_ref());
            }
            ChatViewEvent::OpenFile(raw_path) => {
                let resolved = self.resolve_diff_path(raw_path.as_ref());

                cx.open_with_system(&resolved);
            }
            ChatViewEvent::RevealFile(raw_path) => {
                let resolved = self.resolve_diff_path(raw_path.as_ref());

                cx.reveal_path(&resolved);
            }
            ChatViewEvent::OpenImageLightbox(request) => {
                let request = request.clone();

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_image_lightbox(request, cx);
                });
            }
            ChatViewEvent::OpenMermaidLightbox(request) => {
                let request = request.clone();

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_mermaid_lightbox(request, cx);
                });
            }
            ChatViewEvent::OpenParentChat(parent_chat_id) => {
                let parent_chat_id = parent_chat_id.clone();

                self.store.update(cx, |store, cx| {
                    store.select_chat(&parent_chat_id, cx);
                });
            }
            ChatViewEvent::OpenSubagent {
                chat_id,
                subagent_id,
            } => {
                self.open_subagent_sheet(chat_id.clone(), subagent_id.clone(), cx);
            }
            ChatViewEvent::StopSubagent {
                chat_id,
                subagent_id,
            } => {
                self.stop_subagent_for_chat(chat_id.clone(), subagent_id.clone(), cx);
            }
            ChatViewEvent::OpenBackgroundTask { chat_id, task_id } => {
                self.open_background_task_sheet(chat_id.clone(), task_id.clone(), cx);
            }
            ChatViewEvent::LoadBackgroundTaskOutput { chat_id, task_id } => {
                self.load_inline_background_task_output(chat_id.clone(), task_id.clone(), cx);
            }
            ChatViewEvent::StopBackgroundTask { chat_id, task_id } => {
                self.stop_background_task_for_chat(chat_id.clone(), task_id.clone(), cx);
            }
            ChatViewEvent::ProceedArtifact {
                chat_id,
                artifact_id,
                title,
                ..
            } => {
                let target_chat = chat_id.clone();
                let target_artifact = artifact_id.clone();
                let prompt_text = format!("Proceed with {}", title.as_ref());
                let entity = cx.entity().clone();
                let bridge = self.store.read(cx).bridge().clone();

                let _ = bridge.set_artifact_status(
                    &target_chat,
                    target_artifact.as_ref(),
                    ArtifactStatus::Approved,
                );

                let win_handle = cx
                    .active_window()
                    .or_else(|| cx.windows().into_iter().next());

                if let Some(handle) = win_handle {
                    let _ = handle.update(cx, |_root, window, cx| {
                        entity.update(cx, |this, cx| {
                            this.submit_prompt_for_active_chat(
                                Some(&target_chat),
                                prompt_text,
                                Vec::new(),
                                Vec::new(),
                                false,
                                window,
                                cx,
                            );
                        });
                    });
                }
            }
            ChatViewEvent::OpenArtifact { path, .. } => {
                if let Some(raw_path) = path {
                    let resolved = self.resolve_diff_path(raw_path.as_ref());

                    cx.open_with_system(&resolved);
                }
            }
            ChatViewEvent::ForkTurn {
                chat_id,
                turn,
                preview,
                is_latest_turn,
            } => {
                let chat_id = chat_id.clone();
                let turn = *turn;
                let preview = preview.clone();
                let is_latest_turn = *is_latest_turn;

                self.overlays.update(cx, |overlays, cx| {
                    overlays.confirm_fork_turn(chat_id, turn, preview, is_latest_turn, cx);
                });
            }
            ChatViewEvent::RewindTurn {
                chat_id,
                turn,
                preview,
                capabilities,
            } => {
                let chat_id = chat_id.clone();
                let turn = *turn;
                let preview = preview.clone();
                let capabilities = *capabilities;

                self.overlays.update(cx, |overlays, cx| {
                    overlays.confirm_rewind_turn(chat_id, turn, preview, capabilities, cx);
                });
            }
            ChatViewEvent::LoadOlderHistory {
                chat_id,
                before_index,
            } => {
                let bridge = self.store.read(cx).bridge().clone();
                let target_chat = chat_id.clone();
                let before = *before_index;

                let pane_weak = self
                    .cached_views
                    .get(&target_chat)
                    .map(|entry| entry.pane.downgrade());

                let Some(pane_weak) = pane_weak else {
                    return;
                };

                let bg_task = cx.background_spawn(async move {
                    bridge.load_history_page(&target_chat, before, HISTORY_PAGE_SIZE)
                });

                cx.spawn(async move |_this, cx| match bg_task.await {
                    Ok(page) => {
                        let start_index = page.cursor_start_index();

                        let _ = pane_weak.update(cx, |pane, cx| {
                            pane.prepend_history_page(
                                page.items,
                                start_index,
                                page.total_items,
                                cx,
                            );
                        });
                    }
                    Err(_) => {
                        let _ = pane_weak.update(cx, |pane, cx| {
                            pane.mark_history_load_failed(cx);
                        });
                    }
                })
                .detach();
            }
            ChatViewEvent::SlotsChanged {
                chat_id,
                phase_changed,
                title_changed,
                composer_slots_changed,
            } => {
                let Some(entry) = self.cached_views.get(chat_id) else {
                    return;
                };

                let (slots, plan_docked, latest_preview, changed_files, latest_activity_at_ms) = {
                    let pane_ref = entry.pane.read(cx);

                    (
                        pane_ref.slots().clone(),
                        pane_ref.is_plan_docked(),
                        pane_ref.latest_assistant_preview(),
                        pane_ref.changed_file_count(),
                        pane_ref.latest_activity_at_ms(),
                    )
                };

                let activity = derive_chat_activity(&slots, latest_preview, changed_files);

                self.store.update(cx, |store, cx| {
                    store.sync_chat_activity(chat_id, activity, cx);

                    if let Some(updated_at_ms) = latest_activity_at_ms {
                        store.sync_chat_updated_at(chat_id, updated_at_ms, cx);
                    }
                });

                if *phase_changed {
                    let phase = slots.phase;

                    if matches!(
                        phase,
                        ChatPhase::Ready
                            | ChatPhase::Prompting
                            | ChatPhase::AwaitingPermission
                            | ChatPhase::Idle
                    ) && !self.reconnecting_auth_chats.contains(chat_id)
                    {
                        self.auth_overrides.remove(chat_id);
                    }

                    let approval_subagent_label = first_pending_subagent_label(&slots);

                    self.store.update(cx, |store, cx| {
                        store.update_chat_phase_with_approval_subagent(
                            chat_id,
                            phase,
                            approval_subagent_label,
                            cx,
                        );

                        if phase.is_working() {
                            store.clear_external_sync_modified(chat_id, cx);
                        }
                    });

                    if self.active_chat_id.as_ref() == Some(chat_id) {
                        self.status_bar.update(cx, |bar, cx| {
                            bar.set_phase(phase, cx);
                        });

                        self.sync_git_branch_polling(cx);
                    }

                    if phase == ChatPhase::Ready
                        && self.active_chat_id.as_ref() == Some(chat_id)
                        && let Some(chat) = self.last_slice.active_chat.clone()
                    {
                        if self.window_visible {
                            self.fetch_git_branch(chat.cwd, cx);
                        }

                        let bridge = self.store.read(cx).bridge().clone();
                        let provider_id = chat.provider_id.clone();
                        let provider_id_for_bg = provider_id.clone();
                        let store_weak = self.store.downgrade();

                        let bg_task = cx.background_spawn(async move {
                            bridge.provider_discovered_models(&provider_id_for_bg)
                        });

                        cx.spawn(async move |_this, cx| {
                            let discovered = bg_task.await;

                            if !discovered.is_empty() {
                                let _ = store_weak.update(cx, |store, cx| {
                                    store.set_provider_discovered_models(
                                        provider_id,
                                        discovered,
                                        cx,
                                    );
                                });
                            }
                        })
                        .detach();
                    }
                }

                if *title_changed {
                    let title = slots.title.clone();

                    self.store.update(cx, |store, cx| {
                        store.sync_chat_title(chat_id, title, cx);
                    });
                }

                if self.window_visible
                    && (*composer_slots_changed || *phase_changed)
                    && self.active_chat_id.as_ref() == Some(chat_id)
                    && let Some(chat) = self.last_slice.active_chat.as_ref()
                {
                    let is_live = self.store.read(cx).bridge().is_chat_live(chat_id);

                    let next_state =
                        self.build_composer_session_state(chat, is_live, &slots, plan_docked, cx);

                    self.composer.update(cx, |composer, cx| {
                        composer.sync_session(next_state, cx);
                    });
                }

                if let Some((sheet_chat_id, sheet, _)) = &self.subagent_sheet
                    && sheet_chat_id == chat_id
                {
                    let sheet = sheet.clone();

                    sheet.update(cx, |sheet, cx| {
                        sheet.sync_parent_slots(
                            slots.subagents.clone().unwrap_or_default(),
                            slots.pending_permissions.clone(),
                            slots.pending_questions.clone().unwrap_or_default(),
                            slots.pending_url_elicitations.clone().unwrap_or_default(),
                            cx,
                        );
                    });
                }

                if let Some((sheet_chat_id, sheet, _)) = &self.background_task_sheet
                    && sheet_chat_id == chat_id
                {
                    let task_id = sheet.read(cx).task_id().clone();

                    if let Some(updated_task) = slots
                        .background_tasks
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .find(|t| t.task_id == task_id)
                        .cloned()
                    {
                        let sheet = sheet.clone();

                        sheet.update(cx, |sheet, cx| {
                            sheet.sync_task(updated_task, cx);
                        });
                    }
                }

                if *composer_slots_changed && self.active_chat_id.as_ref() == Some(chat_id) {
                    cx.notify();
                }
            }
            ChatViewEvent::MetricsChanged { chat_id, metrics } => {
                if self.window_visible && self.active_chat_id.as_ref() == Some(chat_id) {
                    let next = metrics.clone();

                    self.status_bar.update(cx, |bar, cx| {
                        bar.set_metrics(next, cx);
                    });
                }
            }
            ChatViewEvent::PlanDockedChanged { chat_id, docked } => {
                if self.active_chat_id.as_ref() == Some(chat_id) {
                    let next_docked = *docked;

                    self.composer.update(cx, |composer, cx| {
                        composer.set_plan_docked(next_docked, cx);
                    });
                }
            }
            ChatViewEvent::SubagentsDockedChanged { chat_id, .. } => {
                if self.active_chat_id.as_ref() == Some(chat_id) {
                    cx.notify();
                }
            }
            ChatViewEvent::MinimapChanged { chat_id, state } => {
                if self.active_chat_id.as_ref() == Some(chat_id) {
                    let next_state = state.clone();

                    self.minimap.update(cx, |minimap, cx| {
                        minimap.sync_state(next_state, cx);
                    });
                }
            }
            ChatViewEvent::FocusComposer => {
                self.schedule_focus_composer(cx);
            }
            ChatViewEvent::SendToTerminal(code) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                let drawer = self.store.update(cx, |store, cx| {
                    store.open_or_create_chat_drawer(&chat_id, cx)
                });

                match drawer {
                    Ok(summary) => {
                        if let Some(hosted) = self.hosted_terminals.get(&summary.id) {
                            hosted
                                .pane
                                .read(cx)
                                .paste_command_without_executing(code.as_ref());

                            self.schedule_focus_terminal(summary.id, cx);
                        } else {
                            self.pending_terminal_paste
                                .insert(summary.id, code.to_string());
                        }
                    }
                    Err(err) => {
                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "terminal.create_failed"),
                                Some(err.to_string().into()),
                                cx,
                            );
                        });
                    }
                }
            }
        }
    }

    fn handle_minimap_event(&mut self, event: &MinimapEvent, cx: &mut Context<Self>) {
        let Some(active_chat_id) = self.active_chat_id.clone() else {
            return;
        };

        let Some(pane) = self
            .cached_views
            .get(&active_chat_id)
            .map(|entry| entry.pane.clone())
        else {
            return;
        };

        match event {
            MinimapEvent::ScrollWheel(delta) => {
                let delta = *delta;

                pane.update(cx, |pane, cx| {
                    pane.scroll_by_wheel(delta, cx);
                });
            }
            MinimapEvent::JumpToTurn {
                turn_index,
                item_id,
                seq,
                row_index,
            } => {
                self.schedule_focus_composer(cx);

                if let Some(ix) = *row_index {
                    self.minimap_jump_task = None;

                    pane.update(cx, |pane, cx| {
                        pane.jump_to_turn_row(*turn_index, ix, cx);
                    });

                    return;
                }

                let Some(target_seq) = *seq else {
                    return;
                };

                let before_index = pane.read(cx).cursor().start_index;
                let bridge = self.store.read(cx).bridge().clone();
                let target_chat = active_chat_id.clone();
                let target_item_id = item_id.clone();
                let pane_weak = pane.downgrade();

                let bg_task = cx.background_spawn(async move {
                    bridge.load_history_through_seq(&target_chat, before_index, target_seq)
                });

                self.minimap_jump_task = Some(cx.spawn(async move |this, cx| {
                    let result = bg_task.await;

                    let _ = this.update(cx, |this, cx| {
                        this.minimap.update(cx, |minimap, cx| {
                            minimap.set_pending_jump(None, cx);
                        });
                    });

                    if let Ok(page) = result {
                        let start_index = page.cursor_start_index();

                        let _ = pane_weak.update(cx, |pane, cx| {
                            pane.prepend_history_page(
                                page.items,
                                start_index,
                                page.total_items,
                                cx,
                            );

                            pane.jump_to_item_id(&target_item_id, cx);
                        });
                    }
                }));
            }
        }
    }

    fn handle_composer_event(
        &mut self,
        event: &ComposerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ComposerEvent::HeightChanged(next_height) => {
                if (f32::from(self.composer_height) - f32::from(*next_height)).abs() > 0.5 {
                    self.composer_height = *next_height;

                    cx.notify();
                }
            }
            ComposerEvent::SubmitPrompt {
                text,
                attachments,
                references,
                steer,
            } => {
                self.submit_prompt_for_active_chat(
                    None,
                    text.clone(),
                    attachments.clone(),
                    references.clone(),
                    *steer,
                    window,
                    cx,
                );
            }
            ComposerEvent::ConfirmCacheExpiredSubmit {
                text,
                attachments,
                references,
                steer,
                elapsed_ms,
                ttl_minutes,
            } => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                if self.overlays.read(cx).is_confirm_open() {
                    return;
                }

                self.overlays.update(cx, |overlays, cx| {
                    overlays.confirm_cache_expired_send(
                        chat_id,
                        text.clone(),
                        attachments.clone(),
                        references.clone(),
                        *steer,
                        *elapsed_ms,
                        *ttl_minutes,
                        cx,
                    );
                });
            }
            ComposerEvent::ExecuteClientCommand(command) => {
                self.handle_client_slash_command(command, window, cx);
            }
            ComposerEvent::AttachmentError { title, detail } => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(ToastTone::Warning, title.clone(), detail.clone(), cx);
                });
            }
            ComposerEvent::CancelTurn => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                if self.cancel_pending_trust_check(&chat_id, cx) {
                    return;
                }

                let bridge = self.store.read(cx).bridge().clone();
                let overlays = self.overlays.downgrade();

                bridge.cancel_turn(chat_id, cx, move |result, async_cx| {
                    if let Err(err) = result {
                        let _ = overlays.update(async_cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                "Failed to stop turn",
                                Some(SharedString::from(err)),
                                cx,
                            );
                        });
                    }
                });
            }
            ComposerEvent::SelectProvider(provider_id) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                let result = self.store.update(cx, |store, cx| {
                    store.switch_chat_provider(&chat_id, provider_id, cx)
                });

                match result {
                    Ok(()) => {
                        let had_auth_state = self.auth_overrides.remove(&chat_id).is_some()
                            || self.reconnecting_auth_chats.remove(&chat_id);

                        if had_auth_state {
                            self.store.update(cx, |store, cx| {
                                store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
                            });

                            self.sync_composer_for_active_chat(cx);
                        }
                    }
                    Err(err) => {
                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                "Could not switch provider",
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
                    }
                }
            }
            ComposerEvent::SetConfigOption { config_id, value } => {
                let Some(chat) = self.last_slice.active_chat.clone() else {
                    return;
                };

                if config_id.eq_ignore_ascii_case("mode")
                    && self.active_chat_effective_phase(&chat, cx).is_working()
                {
                    return;
                }

                let bridge = self.store.read(cx).bridge().clone();

                if !bridge.is_chat_live(&chat.chat_id) && !self.composer.read(cx).is_live_session()
                {
                    let current_options = self.composer.read(cx).session_config_options();

                    let is_thought_change = is_thought_level_option_id(config_id)
                        || current_options.iter().any(|opt| {
                            opt.id.eq_ignore_ascii_case(config_id) && opt.is_thought_level()
                        });

                    if is_thought_change
                        && let Some(active_model) = current_options
                            .iter()
                            .find(|opt| {
                                opt.id.eq_ignore_ascii_case("model")
                                    || opt
                                        .category
                                        .as_deref()
                                        .is_some_and(|cat| cat.eq_ignore_ascii_case("model"))
                            })
                            .map(|opt| opt.current_value.trim().to_string())
                            .filter(|val| !val.is_empty())
                    {
                        bridge.record_manual_thought_level(&chat.provider_id, &active_model, value);
                    }

                    bridge.queue_pending_config_option(
                        &chat.chat_id,
                        config_id.clone(),
                        value.clone(),
                    );

                    self.sync_composer_for_active_chat(cx);

                    return;
                }

                let overlays = self.overlays.downgrade();

                bridge.set_config_option(
                    chat.chat_id,
                    config_id.clone(),
                    value.clone(),
                    cx,
                    move |result, async_cx| {
                        if let Err(err) = result {
                            let _ = overlays.update(async_cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    "Failed to update option",
                                    Some(SharedString::from(err)),
                                    cx,
                                );
                            });
                        }
                    },
                );
            }
            ComposerEvent::SetMode(mode_id) => {
                let Some(chat) = self.last_slice.active_chat.clone() else {
                    return;
                };

                if self.active_chat_effective_phase(&chat, cx).is_working() {
                    return;
                }

                let bridge = self.store.read(cx).bridge().clone();

                if !bridge.is_chat_live(&chat.chat_id) && !self.composer.read(cx).is_live_session()
                {
                    bridge.queue_pending_mode(&chat.chat_id, mode_id.clone());

                    self.sync_composer_for_active_chat(cx);

                    return;
                }

                let overlays = self.overlays.downgrade();

                bridge.set_mode(
                    chat.chat_id,
                    mode_id.clone(),
                    cx,
                    move |result, async_cx| {
                        if let Err(err) = result {
                            let _ = overlays.update(async_cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    "Failed to switch mode",
                                    Some(SharedString::from(err)),
                                    cx,
                                );
                            });
                        }
                    },
                );
            }
            ComposerEvent::RemoveQueuedPrompt(item_id) => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store
                        .read(cx)
                        .bridge()
                        .remove_queued_prompt(chat_id, item_id, cx);
                }
            }
            ComposerEvent::PauseQueue => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store.read(cx).bridge().pause_queue(chat_id);
                }
            }
            ComposerEvent::ClearQueue => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store.read(cx).bridge().clear_queue(chat_id);
                }
            }
            ComposerEvent::SetQueuedPromptEditing {
                chat_id,
                item_id,
                editing,
            } => {
                let target_chat_id = chat_id.as_ref().or(self.active_chat_id.as_ref());

                if let Some(target_chat_id) = target_chat_id
                    && let Err(err) = self.store.read(cx).bridge().set_queued_prompt_editing(
                        target_chat_id,
                        item_id,
                        *editing,
                        cx,
                    )
                {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Failed to update queued message state",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
            ComposerEvent::UpdateQueuedPrompt {
                item_id,
                text,
                attachments,
                references,
            } => {
                if let Some(chat_id) = &self.active_chat_id
                    && let Err(err) = self.store.read(cx).bridge().update_queued_prompt(
                        chat_id,
                        item_id,
                        text.clone(),
                        attachments.clone(),
                        references.clone(),
                        cx,
                    )
                {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Failed to save queued message",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
            ComposerEvent::MoveQueuedPrompt { item_id, delta } => {
                if let Some(chat_id) = &self.active_chat_id {
                    self.store
                        .read(cx)
                        .bridge()
                        .move_queued_prompt(chat_id, item_id, *delta);
                }
            }
            ComposerEvent::SteerQueuedPrompt(item_id) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                let bridge = self.store.read(cx).bridge().clone();
                let overlays = self.overlays.downgrade();

                bridge.steer_queued_prompt(
                    chat_id,
                    item_id.clone(),
                    cx,
                    move |result, async_cx| {
                        if let Err(err) = result {
                            let _ = overlays.update(async_cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    "Failed to send queued message",
                                    Some(SharedString::from(err)),
                                    cx,
                                );
                            });
                        }
                    },
                );
            }
            ComposerEvent::ResumeQueue => {
                if let Some(chat_id) = &self.active_chat_id
                    && let Err(err) = self.store.read(cx).bridge().resume_queue(chat_id, cx)
                {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Failed to resume queue",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
            ComposerEvent::RespondPermission {
                request_id,
                decision,
            } => {
                let result = self.active_chat_id.as_ref().map(|chat_id| {
                    self.store.read(cx).bridge().respond_permission(
                        chat_id,
                        request_id,
                        decision.clone(),
                    )
                });

                match result {
                    Some(Ok(())) => {}
                    Some(Err(err)) => {
                        self.composer.update(cx, |composer, cx| {
                            composer.clear_permission_submitting(request_id, cx);
                        });

                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                "Failed to submit approval",
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
                    }
                    None => {
                        self.composer.update(cx, |composer, cx| {
                            composer.clear_permission_submitting(request_id, cx);
                        });
                    }
                }
            }
            ComposerEvent::RespondQuestion {
                request_id,
                decision,
            } => {
                let result = self.active_chat_id.as_ref().map(|chat_id| {
                    self.store.read(cx).bridge().respond_question(
                        chat_id,
                        request_id,
                        decision.clone(),
                    )
                });

                match result {
                    Some(Ok(())) => {}
                    Some(Err(err)) => {
                        self.composer.update(cx, |composer, cx| {
                            composer.clear_question_submitting(request_id, cx);
                        });

                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                "Failed to submit response",
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
                    }
                    None => {
                        self.composer.update(cx, |composer, cx| {
                            composer.clear_question_submitting(request_id, cx);
                        });
                    }
                }
            }
            ComposerEvent::RespondUrl {
                request_id,
                decision,
            } => {
                let result = self.active_chat_id.as_ref().map(|chat_id| {
                    self.store
                        .read(cx)
                        .bridge()
                        .respond_url(chat_id, request_id, *decision)
                });

                match result {
                    Some(Ok(())) => {}
                    Some(Err(err)) => {
                        self.composer.update(cx, |composer, cx| {
                            composer.clear_url_submitting(request_id, cx);
                        });

                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                "Failed to respond to link request",
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
                    }
                    None => {
                        self.composer.update(cx, |composer, cx| {
                            composer.clear_url_submitting(request_id, cx);
                        });
                    }
                }
            }
            ComposerEvent::ReconnectAuth => {
                self.reconnect_active_chat_after_auth(cx);
            }
            ComposerEvent::OpenProviderSettings(provider_id) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_provider_settings(provider_id.clone(), cx);
                });
            }
            ComposerEvent::CopyAuthCommand(command) => {
                cx.write_to_clipboard(ClipboardItem::new_string(command.clone()));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "auth_required.command_copied"),
                        Some(SharedString::from(command.clone())),
                        cx,
                    );
                });
            }
            ComposerEvent::CopySnippet(snippet) => {
                cx.write_to_clipboard(ClipboardItem::new_string(snippet.to_string()));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(ToastTone::Success, tr!(cx, "chat.copied"), None, cx);
                });
            }
            ComposerEvent::OpenImageLightbox(request) => {
                let request = request.clone();

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_image_lightbox(request, cx);
                });
            }
            ComposerEvent::OpenSubagent(subagent_id) => {
                if let Some(chat_id) = self.active_chat_id.clone() {
                    self.open_subagent_sheet(chat_id, subagent_id.clone(), cx);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn submit_confirmed_prompt(
        &mut self,
        chat_id: &ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_prompt_for_active_chat(
            Some(chat_id),
            text,
            attachments,
            references,
            steer,
            window,
            cx,
        );
    }

    fn handle_client_slash_command(
        &mut self,
        command: &ClientSlashCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            ClientSlashCommand::Reset(_) => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                match self
                    .store
                    .update(cx, |store, cx| store.reset_chat(&chat_id, cx))
                {
                    Ok(_) => {
                        self.cached_views.remove(&chat_id);
                        self.auth_overrides.remove(&chat_id);
                        self.reconnecting_auth_chats.remove(&chat_id);
                        self.pending_trust_checks.remove(&chat_id);
                        self.pending_trust_approvals.remove(&chat_id);
                        self.open_subagent_by_chat.remove(&chat_id);

                        if self
                            .subagent_sheet
                            .as_ref()
                            .is_some_and(|(id, _, _)| id == &chat_id)
                        {
                            self.subagent_sheet = None;
                        }

                        self.composer.update(cx, |composer, cx| {
                            composer.clear_draft(window, cx);
                        });

                        let focus_handle = self.composer.read(cx).input_focus_handle(cx);

                        window.focus(&focus_handle, cx);
                    }
                    Err(err) => {
                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "composer.reset_failed"),
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
                    }
                }
            }
            ClientSlashCommand::Fork => {
                let Some(chat_id) = self.active_chat_id.clone() else {
                    return;
                };

                match self
                    .store
                    .update(cx, |store, cx| store.fork_chat(&chat_id, cx))
                {
                    Ok(_) => {
                        self.composer.update(cx, |composer, cx| {
                            composer.clear_draft(window, cx);
                        });

                        let focus_handle = self.composer.read(cx).input_focus_handle(cx);

                        window.focus(&focus_handle, cx);
                    }
                    Err(err) => {
                        self.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "composer.fork_failed"),
                                Some(SharedString::from(err.to_string())),
                                cx,
                            );
                        });
                    }
                }
            }
            ClientSlashCommand::Resume => {
                let workspace_id = self
                    .last_slice
                    .active_workspace
                    .as_ref()
                    .map(|ws| ws.id.clone())
                    .or_else(|| self.store.read(cx).active_workspace_id().cloned());

                if let Some(workspace_id) = workspace_id {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.open_resume_session(workspace_id, cx);
                    });
                }
            }
            ClientSlashCommand::Import => {
                let workspace_id = self
                    .last_slice
                    .active_workspace
                    .as_ref()
                    .map(|ws| ws.id.clone())
                    .or_else(|| self.store.read(cx).active_workspace_id().cloned());

                self.overlays.update(cx, |overlays, cx| {
                    overlays.open_external_sessions_settings(workspace_id, cx);
                });
            }
            ClientSlashCommand::SideChat { .. } => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn submit_prompt_for_active_chat(
        &mut self,
        expected_chat_id: Option<&ChatId>,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };

        if let Some(expected) = expected_chat_id
            && &chat.chat_id != expected
        {
            return;
        }

        let (bridge, provider) = {
            let store = self.store.read(cx);

            let provider = store
                .provider_by_id(&chat.provider_id)
                .or_else(|| store.default_provider())
                .cloned();

            (store.bridge().clone(), provider)
        };

        let Some(provider) = provider else {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(ToastTone::Error, "No provider configured", None, cx);
            });

            return;
        };

        // Ensure the chat has an active patch subscription before starting the turn.
        if self
            .cached_views
            .get(&chat.chat_id)
            .is_none_or(|entry| !entry.attached_live)
            && bridge.runtime().is_some()
        {
            self.attach_chat_entry(&chat, cx);
        }

        self.auth_overrides.remove(&chat.chat_id);

        let is_live = bridge.is_chat_live(&chat.chat_id);
        let effective_phase = self.active_chat_effective_phase(&chat, cx);

        let needs_start_or_reconnect = !is_live || effective_phase == ChatPhase::AuthRequired;
        let is_running = effective_phase.is_working();

        if let Some(pending) = self.pending_trust_checks.get_mut(&chat.chat_id) {
            pending.followups.push(PendingAuthRetryPrompt {
                text,
                attachments,
                references,
                steer,
            });

            self.composer.update(cx, |composer, cx| {
                composer.clear_draft(window, cx);
            });

            return;
        }

        let status_label = needs_start_or_reconnect.then(|| {
            tr!(
                cx,
                "chat.starting_provider",
                provider = provider.name.as_str()
            )
        });

        let optimistic_entry = if !is_running {
            self.cached_views.get(&chat.chat_id).map(|entry| {
                let pane = entry.pane.clone();

                let optimistic_id = pane.update(cx, |pane, cx| {
                    pane.push_optimistic_user_message_with_extras(
                        text.clone(),
                        attachments.clone(),
                        references.clone(),
                        status_label,
                        cx,
                    )
                });

                (pane.downgrade(), optimistic_id)
            })
        } else {
            None
        };

        if !is_running {
            let optimistic_phase = if needs_start_or_reconnect {
                ChatPhase::Starting
            } else {
                ChatPhase::Prompting
            };

            let chat_id = chat.chat_id.clone();

            self.store.update(cx, |store, cx| {
                store.update_chat_phase(&chat_id, optimistic_phase, cx);
            });

            if let Some(entry) = self.cached_views.get(&chat.chat_id) {
                let (mut slots, plan_docked) = {
                    let pane_ref = entry.pane.read(cx);

                    (pane_ref.slots().clone(), pane_ref.is_plan_docked())
                };

                slots.phase = optimistic_phase;

                let next_state =
                    self.build_composer_session_state(&chat, is_live, &slots, plan_docked, cx);

                self.composer.update(cx, |composer, cx| {
                    composer.sync_session(next_state, cx);
                });
            }
        }

        self.composer.update(cx, |composer, cx| {
            composer.clear_draft(window, cx);
        });

        if !is_live && let Some(workspace) = self.last_slice.active_workspace.clone() {
            let auto_pre_trust = self.store.read(cx).preferences().auto_pre_trust_workspaces;

            if bridge.should_prepare_workspace_trust(&workspace, &provider, auto_pre_trust) {
                self.next_trust_check_gen = self.next_trust_check_gen.wrapping_add(1);

                let generation = self.next_trust_check_gen;
                let chat_id = chat.chat_id.clone();
                let workspace_id = chat.workspace_id.clone();
                let trust_bridge = bridge.clone();
                let trust_workspace = workspace.clone();
                let trust_provider = provider.clone();
                let optimistic_for_cancel = optimistic_entry.clone();

                let bg_task = cx.background_spawn(async move {
                    trust_bridge.prepare_workspace_trust(
                        &trust_workspace,
                        &trust_provider,
                        auto_pre_trust,
                    )
                });

                let task_chat_id = chat_id.clone();

                let fg_task = cx.spawn(async move |this, cx| {
                    let prepared = bg_task.await;

                    let _ =
                        this.update(cx, |this, cx| {
                            let is_current = this
                                .pending_trust_checks
                                .get(&task_chat_id)
                                .is_some_and(|pending| pending.generation == generation);

                            if !is_current {
                                return;
                            }

                            let followups = this
                                .pending_trust_checks
                                .remove(&task_chat_id)
                                .map(|pending| pending.followups)
                                .unwrap_or_default();

                            let still_open_and_awake =
                                this.store.read(cx).chats().iter().any(|entry| {
                                    entry.chat_id == task_chat_id && !entry.hibernated
                                });

                            let pane_matches =
                                optimistic_entry.as_ref().is_none_or(|(pane_weak, _)| {
                                    this.cached_views.get(&task_chat_id).is_some_and(|entry| {
                                        pane_weak.upgrade().is_some_and(|pane| pane == entry.pane)
                                    })
                                });

                            if !still_open_and_awake || !pane_matches {
                                if let Some((pane_weak, optimistic_id)) = optimistic_entry {
                                    let _ = pane_weak.update(cx, |pane, cx| {
                                        pane.rollback_optimistic_user_message(&optimistic_id, cx);
                                    });
                                }

                                return;
                            }

                            if let WorkspaceTrustPrepareResult::NeedsApproval {
                                bundle_hash,
                                previously_approved,
                                files,
                                ..
                            } = prepared
                            {
                                this.trust_selected_file_index = 0;

                                this.pending_trust.open(
                                    PendingTrustApproval {
                                        workspace,
                                        chat_id: task_chat_id,
                                        workspace_id,
                                        provider,
                                        text,
                                        attachments,
                                        references,
                                        steer,
                                        optimistic_entry,
                                        bundle_hash,
                                        previously_approved,
                                        files,
                                    },
                                    cx,
                                );

                                cx.notify();

                                return;
                            }

                            this.dispatch_prompt_submission(
                                task_chat_id.clone(),
                                workspace_id.clone(),
                                provider.clone(),
                                text,
                                attachments,
                                references,
                                steer,
                                optimistic_entry,
                                cx,
                            );

                            for followup in followups {
                                this.dispatch_prompt_submission(
                                    task_chat_id.clone(),
                                    workspace_id.clone(),
                                    provider.clone(),
                                    followup.text,
                                    followup.attachments,
                                    followup.references,
                                    followup.steer,
                                    None,
                                    cx,
                                );
                            }
                        });
                });

                self.pending_trust_checks.insert(
                    chat_id,
                    PendingTrustCheck {
                        generation,
                        optimistic_entry: optimistic_for_cancel,
                        followups: Vec::new(),
                        _task: fg_task,
                    },
                );

                return;
            }
        }

        self.dispatch_prompt_submission(
            chat.chat_id,
            chat.workspace_id,
            provider,
            text,
            attachments,
            references,
            steer,
            optimistic_entry,
            cx,
        );
    }

    fn reconnect_active_chat_after_auth(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.last_slice.active_chat.clone() else {
            return;
        };

        if self.reconnecting_auth_chats.contains(&chat.chat_id) {
            return;
        }

        let (bridge, provider) = {
            let store = self.store.read(cx);

            let provider = store
                .provider_by_id(&chat.provider_id)
                .or_else(|| store.default_provider())
                .cloned();

            (store.bridge().clone(), provider)
        };

        let Some(provider) = provider else {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(ToastTone::Error, "No provider configured", None, cx);
            });

            return;
        };

        if self
            .cached_views
            .get(&chat.chat_id)
            .is_none_or(|entry| !entry.attached_live)
            && bridge.runtime().is_some()
        {
            self.attach_chat_entry(&chat, cx);
        }

        self.reconnecting_auth_chats.insert(chat.chat_id.clone());

        self.sync_composer_for_active_chat(cx);

        let has_retry_prompt = self
            .auth_overrides
            .get(&chat.chat_id)
            .is_some_and(|override_info| override_info.retry_prompt.is_some());

        let this_weak = cx.weak_entity();
        let target_chat_id = chat.chat_id.clone();
        let target_workspace_id = chat.workspace_id.clone();
        let target_provider = provider.clone();

        bridge.reconnect_chat_after_auth(
            chat.chat_id,
            chat.workspace_id,
            provider,
            !has_retry_prompt,
            cx,
            move |result, async_cx| {
                let _ = this_weak.update(async_cx, |this, cx| {
                    this.reconnecting_auth_chats.remove(&target_chat_id);

                    match result {
                        Ok(()) => {
                            let pending_retry = this
                                .auth_overrides
                                .remove(&target_chat_id)
                                .and_then(|override_info| override_info.retry_prompt);

                            this.store.update(cx, |store, cx| {
                                store.update_chat_phase(&target_chat_id, ChatPhase::Ready, cx);
                            });

                            if let Some(retry) = pending_retry {
                                let optimistic_entry =
                                    this.cached_views.get(&target_chat_id).map(|entry| {
                                        let pane = entry.pane.clone();

                                        let optimistic_id = pane.update(cx, |pane, cx| {
                                            pane.push_optimistic_user_message_with_extras(
                                                retry.text.clone(),
                                                retry.attachments.clone(),
                                                retry.references.clone(),
                                                None,
                                                cx,
                                            )
                                        });

                                        (pane.downgrade(), optimistic_id)
                                    });

                                this.dispatch_prompt_submission(
                                    target_chat_id.clone(),
                                    target_workspace_id.clone(),
                                    target_provider.clone(),
                                    retry.text,
                                    retry.attachments,
                                    retry.references,
                                    retry.steer,
                                    optimistic_entry,
                                    cx,
                                );
                            } else {
                                if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                                    this.sync_composer_for_active_chat(cx);
                                }

                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.push_toast(
                                        ToastTone::Success,
                                        tr!(cx, "auth_required.reconnected_toast"),
                                        None,
                                        cx,
                                    );
                                });
                            }
                        }
                        Err(err) => {
                            if err.is_auth_required {
                                this.auth_overrides
                                    .entry(target_chat_id.clone())
                                    .and_modify(|override_info| {
                                        override_info.error_message = err.message.clone();
                                    })
                                    .or_insert_with(|| AuthRequiredOverride {
                                        error_message: err.message.clone(),
                                        retry_prompt: None,
                                    });

                                this.store.update(cx, |store, cx| {
                                    store.update_chat_phase(
                                        &target_chat_id,
                                        ChatPhase::AuthRequired,
                                        cx,
                                    );
                                });
                            } else {
                                this.auth_overrides.remove(&target_chat_id);

                                this.store.update(cx, |store, cx| {
                                    store.update_chat_phase(&target_chat_id, ChatPhase::Error, cx);
                                });
                            }

                            if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                                this.sync_composer_for_active_chat(cx);
                            }

                            if !err.is_auth_required {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.push_toast(
                                        ToastTone::Error,
                                        tr!(cx, "auth_required.reconnect_failed"),
                                        Some(SharedString::from(err.message)),
                                        cx,
                                    );
                                });
                            }
                        }
                    }
                });
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_prompt_submission(
        &mut self,
        chat_id: ChatId,
        workspace_id: WorkspaceId,
        provider: ProviderConfig,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        optimistic_entry: Option<(WeakEntity<ChatView>, TranscriptItemId)>,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).bridge().clone();
        let overlays = self.overlays.downgrade();
        let store_weak = self.store.downgrade();
        let this_weak = cx.weak_entity();
        let chat_id_for_err = chat_id.clone();

        let retry_candidate = PendingAuthRetryPrompt {
            text: text.clone(),
            attachments: attachments.clone(),
            references: references.clone(),
            steer,
        };

        self.store.update(cx, |store, cx| {
            store.clear_external_sync_modified(&chat_id, cx);
            store.sync_chat_updated_at(&chat_id, now_ms(), cx);
        });

        bridge.submit_prompt(
            chat_id,
            workspace_id,
            provider,
            text,
            attachments,
            references,
            steer,
            cx,
            move |result, async_cx| {
                if let Err(err) = result {
                    if let Some((pane_weak, optimistic_id)) = optimistic_entry {
                        let _ = pane_weak.update(async_cx, |pane, cx| {
                            pane.rollback_optimistic_user_message(&optimistic_id, cx);
                        });
                    }

                    if err.is_auth_required {
                        let error_message = err.message;

                        let _ = this_weak.update(async_cx, |this, cx| {
                            this.auth_overrides.insert(
                                chat_id_for_err.clone(),
                                AuthRequiredOverride {
                                    error_message,
                                    retry_prompt: Some(retry_candidate),
                                },
                            );

                            this.store.update(cx, |store, cx| {
                                store.update_chat_phase(
                                    &chat_id_for_err,
                                    ChatPhase::AuthRequired,
                                    cx,
                                );
                            });

                            if this.active_chat_id.as_ref() == Some(&chat_id_for_err) {
                                this.sync_composer_for_active_chat(cx);
                            }
                        });
                    } else {
                        let _ = store_weak.update(async_cx, |store, cx| {
                            store.update_chat_phase(&chat_id_for_err, ChatPhase::Error, cx);
                        });

                        let _ = overlays.update(async_cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                "Failed to send message",
                                Some(SharedString::from(err.message)),
                                cx,
                            );
                        });
                    }
                }
            },
        );
    }

    fn resolve_workspace_trust(
        &mut self,
        approval: Option<RepoScriptApprovalMode>,
        continue_prompt: bool,
        cx: &mut Context<Self>,
    ) {
        let pending = self
            .pending_trust
            .current()
            .map(|(pending, _)| pending.clone());

        self.pending_trust.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |this| &mut this.pending_trust,
            cx,
        );

        let Some(pending) = pending else {
            return;
        };

        if !continue_prompt {
            if let Some((pane_weak, optimistic_id)) = pending.optimistic_entry {
                let _ = pane_weak.update(cx, |pane, cx| {
                    pane.rollback_optimistic_user_message(&optimistic_id, cx);
                });
            }

            let chat_id = pending.chat_id.clone();

            self.store.update(cx, |store, cx| {
                store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
            });

            if let Some(entry) = self.cached_views.get(&pending.chat_id) {
                let (slots, plan_docked, latest_preview, changed_files) = {
                    let pane_ref = entry.pane.read(cx);

                    (
                        pane_ref.slots().clone(),
                        pane_ref.is_plan_docked(),
                        pane_ref.latest_assistant_preview(),
                        pane_ref.changed_file_count(),
                    )
                };

                let activity = derive_chat_activity(&slots, latest_preview, changed_files);

                self.store.update(cx, |store, cx| {
                    store.sync_chat_activity(&pending.chat_id, activity, cx);
                });

                let fallback_summary = self
                    .last_slice
                    .active_chat
                    .as_ref()
                    .filter(|chat| chat.chat_id == pending.chat_id)
                    .cloned();

                let next_state = if let Some(summary) = fallback_summary {
                    self.build_composer_session_state(&summary, false, &slots, plan_docked, cx)
                } else {
                    ComposerSessionState::from_slots(
                        Some(pending.workspace.clone()),
                        pending.provider.id.clone(),
                        pending.provider.kind(),
                        false,
                        &slots,
                        plan_docked,
                    )
                    .with_chat_id(pending.chat_id.clone())
                };

                self.composer.update(cx, |composer, cx| {
                    composer.sync_session(next_state, cx);
                });
            }

            return;
        }

        if let Some(mode) = approval {
            let bridge = self.store.read(cx).bridge().clone();
            let auto_pre_trust = self.store.read(cx).preferences().auto_pre_trust_workspaces;

            let digests: Vec<RepoScriptFileDigest> = pending
                .files
                .iter()
                .map(|file| RepoScriptFileDigest {
                    display_path: file.display_path.clone(),
                    sha256: file.sha256.clone(),
                })
                .collect();

            let approve_workspace = pending.workspace.clone();
            let approve_provider = pending.provider.clone();
            let bundle_hash = pending.bundle_hash.clone();

            let bg_task = cx.background_spawn(async move {
                let _ = bridge.approve_workspace_trust(
                    &approve_workspace,
                    &approve_provider,
                    auto_pre_trust,
                    bundle_hash,
                    digests,
                    mode,
                );
            });

            let chat_id = pending.chat_id.clone();
            let task_chat_id = chat_id.clone();

            let fg_task = cx.spawn(async move |this, cx| {
                bg_task.await;

                let _ = this.update(cx, |this, cx| {
                    this.pending_trust_approvals.remove(&task_chat_id);

                    this.store.update(cx, |store, cx| {
                        store.refresh_repo_script_trusts(cx);
                    });

                    let still_open_and_awake = this
                        .store
                        .read(cx)
                        .chats()
                        .iter()
                        .any(|entry| entry.chat_id == task_chat_id && !entry.hibernated);

                    if !still_open_and_awake {
                        if let Some((pane_weak, optimistic_id)) = pending.optimistic_entry {
                            let _ = pane_weak.update(cx, |pane, cx| {
                                pane.rollback_optimistic_user_message(&optimistic_id, cx);
                            });
                        }

                        return;
                    }

                    this.dispatch_prompt_submission(
                        pending.chat_id,
                        pending.workspace_id,
                        pending.provider,
                        pending.text,
                        pending.attachments,
                        pending.references,
                        pending.steer,
                        pending.optimistic_entry,
                        cx,
                    );
                });
            });

            self.pending_trust_approvals.insert(chat_id, fg_task);

            return;
        }

        self.dispatch_prompt_submission(
            pending.chat_id,
            pending.workspace_id,
            pending.provider,
            pending.text,
            pending.attachments,
            pending.references,
            pending.steer,
            pending.optimistic_entry,
            cx,
        );
    }

    fn cancel_pending_trust_check(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) -> bool {
        let Some(pending) = self.pending_trust_checks.remove(chat_id) else {
            return false;
        };

        if let Some((pane_weak, optimistic_id)) = pending.optimistic_entry {
            let _ = pane_weak.update(cx, |pane, cx| {
                pane.rollback_optimistic_user_message(&optimistic_id, cx);
            });
        }

        self.store.update(cx, |store, cx| {
            store.update_chat_phase(chat_id, ChatPhase::Idle, cx);
        });

        if self.active_chat_id.as_ref() == Some(chat_id) {
            self.sync_composer_for_active_chat(cx);
        }

        true
    }

    fn fetch_git_branch(&self, cwd: String, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).bridge().clone();
        let target_cwd = cwd.clone();
        let weak_self = cx.weak_entity();
        let status_bar = self.status_bar.downgrade();

        bridge.read_git_branch(PathBuf::from(cwd), cx, move |branch, async_cx| {
            let matches_active_cwd = weak_self
                .read_with(async_cx, |this, _| {
                    this.last_git_cwd.as_deref() == Some(target_cwd.as_str())
                })
                .unwrap_or(false);

            if !matches_active_cwd {
                return;
            }

            let _ = status_bar.update(async_cx, |bar, cx| {
                bar.set_git_branch(Some(branch), cx);
            });
        });
    }

    fn render_welcome(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let store_ref = self.store.read(cx);
        let workspaces = store_ref.workspaces().to_vec();
        let active_ws = self.last_slice.active_workspace.clone();
        let merged_profiles = store_ref.merged_terminal_profiles();

        let default_profile_id = store_ref
            .effective_default_terminal_profile()
            .map(|profile| profile.id);

        let overlays_add = self.overlays.clone();
        let store_start_chat = self.store.clone();
        let overlays_start_chat = self.overlays.clone();
        let store_start_term = self.store.clone();
        let overlays_start_term = self.overlays.clone();
        let store_term_menu = self.store.clone();
        let overlays_term_menu = self.overlays.clone();
        let active_ws_id = active_ws.as_ref().map(|ws| ws.id.clone());

        let mut actions = div().flex().items_center().gap(px(10.0)).pt(px(4.0));

        if let Some(ws_id) = active_ws_id {
            let ws_id_chat = ws_id.clone();
            let ws_id_term = ws_id.clone();
            let ws_id_menu = ws_id;

            let split_bg = theme.bg_control;
            let split_hover_bg = theme.bg_control_hover;
            let split_fg = theme.fg_secondary;
            let split_hover_fg = theme.fg_primary;
            let split_divider = theme.border_subtle;
            let split_height = UiSize::Md.height();
            let split_text_size = UiSize::Md.text_size();
            let split_icon_size = UiSize::Md.icon_size();

            let visible_profiles: Vec<_> = merged_profiles
                .into_iter()
                .filter(|profile| !profile.hidden)
                .collect();

            let term_main_btn = div()
                .id("welcome-start-terminal")
                .debug_selector(|| "welcome-start-terminal".to_string())
                .flex()
                .items_center()
                .gap(px(6.0))
                .h_full()
                .pl(px(14.0))
                .pr(px(11.0))
                .rounded_l_full()
                .cursor_pointer()
                .text_size(split_text_size)
                .font_weight(FontWeight::MEDIUM)
                .text_color(split_fg)
                .hover(move |style| style.bg(split_hover_bg).text_color(split_hover_fg))
                .child(
                    Icon::new(IconName::Terminal)
                        .size(split_icon_size)
                        .color(split_fg),
                )
                .child(tr!(cx, "terminal.new"))
                .on_click(move |_event, _window, cx| {
                    let result = store_start_term.update(cx, |store, cx| {
                        store.create_terminal_tab(Some(ws_id_term.clone()), None, None, cx)
                    });

                    if let Err(err) = result {
                        overlays_start_term.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "terminal.new"),
                                Some(err.to_string().into()),
                                cx,
                            );
                        });
                    }
                });

            let term_profiles_menu = PopoverMenu::new("welcome-terminal-profiles-menu")
                .attach(Anchor::BottomRight)
                .anchor(Anchor::TopRight)
                .offset(point(px(0.0), px(4.0)))
                .min_width(px(220.0))
                .trigger_with_open(move |is_open, _window, cx| {
                    let trigger_theme = cx.theme();

                    let active_bg = if is_open {
                        trigger_theme.bg_control_hover
                    } else {
                        Hsla::transparent_black()
                    };

                    let icon_color = if is_open {
                        trigger_theme.fg_primary
                    } else {
                        trigger_theme.fg_secondary
                    };

                    div()
                        .id("welcome-terminal-profiles-trigger")
                        .debug_selector(|| "welcome-terminal-profiles-trigger".to_string())
                        .flex()
                        .items_center()
                        .justify_center()
                        .h(split_height)
                        .pl(px(8.0))
                        .pr(px(10.0))
                        .rounded_r_full()
                        .bg(active_bg)
                        .cursor_pointer()
                        .hover(move |style| style.bg(split_hover_bg))
                        .child(
                            Icon::new(IconName::ChevronDown)
                                .size(px(14.0))
                                .color(icon_color),
                        )
                })
                .items(move |_window, cx| {
                    let mut items = Vec::new();

                    if visible_profiles.is_empty() {
                        let store_item = store_term_menu.clone();
                        let overlays_item = overlays_term_menu.clone();
                        let ws_item = ws_id_menu.clone();

                        items.push(
                            ContextMenuItem::action(
                                tr!(cx, "terminal.default_title"),
                                move |_window, cx| {
                                    let result = store_item.update(cx, |store, cx| {
                                        store.create_terminal_tab(
                                            Some(ws_item.clone()),
                                            None,
                                            None,
                                            cx,
                                        )
                                    });

                                    if let Err(err) = result {
                                        overlays_item.update(cx, |overlays, cx| {
                                            overlays.push_toast(
                                                ToastTone::Error,
                                                tr!(cx, "terminal.new"),
                                                Some(err.to_string().into()),
                                                cx,
                                            );
                                        });
                                    }
                                },
                            )
                            .with_icon(IconName::Terminal)
                            .with_debug_selector("welcome-terminal-profile:default"),
                        );
                    } else {
                        for profile in &visible_profiles {
                            let store_item = store_term_menu.clone();
                            let overlays_item = overlays_term_menu.clone();
                            let ws_item = ws_id_menu.clone();
                            let profile_id = profile.id.clone();
                            let icon = terminal_profile_icon(Some(profile.icon));
                            let is_default = default_profile_id.as_ref() == Some(&profile.id);

                            let mut item = ContextMenuItem::action(
                                profile.name.clone(),
                                move |_window, cx| {
                                    let result = store_item.update(cx, |store, cx| {
                                        store.create_terminal_tab(
                                            Some(ws_item.clone()),
                                            Some(profile_id.clone()),
                                            None,
                                            cx,
                                        )
                                    });

                                    if let Err(err) = result {
                                        overlays_item.update(cx, |overlays, cx| {
                                            overlays.push_toast(
                                                ToastTone::Error,
                                                tr!(cx, "terminal.new"),
                                                Some(err.to_string().into()),
                                                cx,
                                            );
                                        });
                                    }
                                },
                            )
                            .with_icon(icon)
                            .with_debug_selector(format!(
                                "welcome-terminal-profile:{}",
                                profile.id.as_str()
                            ));

                            if is_default {
                                item = item.with_badge(tr!(cx, "workspace.default_badge"));
                            }

                            items.push(item);
                        }
                    }

                    items.push(ContextMenuItem::Separator);

                    let overlays_manage = overlays_term_menu.clone();

                    items.push(
                        ContextMenuItem::action(
                            tr!(cx, "workspace.manage_terminal_profiles"),
                            move |_window, cx| {
                                overlays_manage.update(cx, |overlays, cx| {
                                    overlays.open_terminal_settings(cx);
                                });
                            },
                        )
                        .with_icon(IconName::Settings)
                        .with_debug_selector("welcome-manage-terminal-profiles"),
                    );

                    items
                });

            let term_split_button = div()
                .debug_selector(|| "welcome-terminal-split-button".to_string())
                .flex()
                .items_center()
                .h(split_height)
                .rounded_full()
                .bg(split_bg)
                .child(term_main_btn)
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(16.0))
                        .bg(split_divider)
                        .flex_shrink_0(),
                )
                .child(term_profiles_menu);

            actions = actions
                .child(
                    div()
                        .debug_selector(|| "welcome-start-chat".to_string())
                        .child(
                            Button::new("welcome-start-chat", tr!(cx, "nav.new_chat"))
                                .primary()
                                .icon(IconName::Plus)
                                .on_click(move |_event, _window, cx| {
                                    let result = store_start_chat.update(cx, |store, cx| {
                                        store.create_chat(Some(ws_id_chat.clone()), None, None, cx)
                                    });

                                    if let Err(err) = result {
                                        overlays_start_chat.update(cx, |overlays, cx| {
                                            overlays.push_toast(
                                                ToastTone::Error,
                                                "Could not start conversation",
                                                Some(err.to_string().into()),
                                                cx,
                                            );
                                        });
                                    }
                                }),
                        ),
                )
                .child(term_split_button);
        } else {
            actions = actions.child(
                Button::new("welcome-add-workspace", tr!(cx, "workspace.add"))
                    .primary()
                    .icon(IconName::Folder)
                    .on_click(move |_event, _window, cx| {
                        overlays_add.update(cx, |overlays, cx| {
                            overlays.open_add_workspace(cx);
                        });
                    }),
            );
        }

        let mut content = div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .w_full()
            .max_w(px(560.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(22.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.fg_primary)
                            .child(tr!(cx, "chat.welcome_title")),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme.fg_muted)
                            .child(tr!(cx, "chat.welcome_subtitle")),
                    ),
            );

        if let Some(ws) = &active_ws {
            let ws_icon = if ws.temporary {
                IconName::FolderClock
            } else {
                IconName::Folder
            };

            let mut card_trailing = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

            if ws.temporary {
                let ws_id_activate = ws.id.clone();
                let store_activate = self.store.clone();
                let overlays_activate = self.overlays.clone();

                card_trailing = card_trailing
                    .child(Badge::new(tr!(cx, "workspace.temporary_badge")).tone(UiTone::Neutral))
                    .child(
                        Button::new("welcome-activate-workspace", tr!(cx, "workspace.activate"))
                            .secondary()
                            .size(UiSize::Sm)
                            .icon(IconName::Check)
                            .on_click(move |_event, _window, cx| {
                                let result = store_activate.update(cx, |store, cx| {
                                    store.activate_workspace(&ws_id_activate, cx)
                                });

                                if let Ok(true) = result {
                                    overlays_activate.update(cx, |overlays, cx| {
                                        overlays.push_toast(
                                            ToastTone::Success,
                                            tr!(cx, "workspace.activated"),
                                            None,
                                            cx,
                                        );
                                    });
                                }
                            }),
                    );
            } else {
                card_trailing = card_trailing.child(
                    Badge::new(tr!(cx, "workspace.count", count = workspaces.len()))
                        .tone(UiTone::Neutral),
                );
            }

            content = content.child(
                Card::new().padding(14.0).child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .child(Icon::new(ws_icon).size(px(15.0)).color(theme.fg_muted))
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .text_size(px(13.0))
                                        .text_color(theme.fg_secondary)
                                        .child(format!("{}  ({})", ws.name, ws.root_path)),
                                ),
                        )
                        .child(card_trailing),
                ),
            );
        }

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(content.child(actions))
    }

    fn render_hibernated(
        &self,
        chat: &ChatSummary,
        workspace: Option<&WorkspaceConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let chat_id_resume = chat.chat_id.clone();
        let chat_id_close = chat.chat_id.clone();
        let display_title = display_chat_title(&chat.title, cx);
        let title_for_close = display_title.to_string();
        let store_resume = self.store.clone();
        let this_close = cx.entity().clone();

        let provider_label = self
            .last_slice
            .provider_name
            .clone()
            .unwrap_or_else(|| chat.provider_kind.as_str().to_string());

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(
                div()
                    .debug_selector(|| "hibernated-chat-card".to_string())
                    .w_full()
                    .max_w(px(460.0))
                    .child(
                        Card::new().padding(24.0).child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(14.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(44.0))
                                        .rounded_full()
                                        .bg(theme.bg_control)
                                        .child(
                                            Icon::new(IconName::Moon)
                                                .size(px(20.0))
                                                .color(theme.fg_secondary),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_size(px(16.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.fg_primary)
                                                .child(tr!(cx, "chat.hibernated_title")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .text_color(theme.fg_secondary)
                                                .child(display_title),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(theme.fg_muted)
                                                .child(tr!(cx, "chat.hibernated_subtitle")),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(Badge::new(provider_label).tone(UiTone::Neutral))
                                        .when_some(workspace, |row, ws| {
                                            row.child(
                                                Badge::new(ws.name.clone()).tone(UiTone::Neutral),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .debug_selector(|| {
                                                    "hibernated-resume-btn".to_string()
                                                })
                                                .child(
                                                    Button::new(
                                                        "hibernated-resume-btn",
                                                        tr!(cx, "chat.resume"),
                                                    )
                                                    .primary()
                                                    .icon(IconName::Play)
                                                    .on_click(move |_event, _window, cx| {
                                                        store_resume.update(cx, |store, cx| {
                                                            store.resume_chat(&chat_id_resume, cx);
                                                        });
                                                    }),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .debug_selector(|| {
                                                    "hibernated-close-btn".to_string()
                                                })
                                                .child(
                                                    Button::new(
                                                        "hibernated-close-btn",
                                                        tr!(cx, "chat.close_tab"),
                                                    )
                                                    .outline()
                                                    .icon(IconName::X)
                                                    .on_click(move |_event, _window, cx| {
                                                        let chat_id = chat_id_close.clone();
                                                        let title = title_for_close.clone();

                                                        this_close.update(cx, |this, cx| {
                                                            this.request_close_hibernated_chat(
                                                                chat_id, title, cx,
                                                            );
                                                        });
                                                    }),
                                                ),
                                        ),
                                ),
                        ),
                    ),
            )
    }

    fn check_external_sync_in_background(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self
            .store
            .read(cx)
            .preferences()
            .monitor_external_session_changes
        {
            return;
        }

        let now = Instant::now();

        if !force
            && self.last_external_sync_check_at.is_some_and(|last| {
                now.saturating_duration_since(last) < EXTERNAL_SYNC_FOCUS_THROTTLE
            })
        {
            return;
        }

        self.last_external_sync_check_at = Some(now);

        let (bridge, chat_ids) = {
            let store = self.store.read(cx);

            (store.bridge().clone(), store.open_awake_chat_ids())
        };

        if chat_ids.is_empty() {
            return;
        }

        let store_weak = self.store.downgrade();

        bridge.check_external_sync_for_chats(chat_ids, cx, move |statuses, async_cx| {
            if statuses.is_empty() {
                return;
            }

            let _ = store_weak.update(async_cx, |store, cx| {
                store.apply_external_sync_statuses(statuses, cx);
            });
        });
    }

    fn reload_external_chat(&mut self, chat_id: ChatId, cx: &mut Context<Self>) {
        if !self.reloading_external_chats.insert(chat_id.clone()) {
            return;
        }

        let (bridge, provider) = {
            let store = self.store.read(cx);

            let provider = store
                .chats()
                .iter()
                .find(|chat| chat.chat_id == chat_id)
                .and_then(|chat| store.provider_by_id(&chat.provider_id))
                .cloned();

            (store.bridge().clone(), provider)
        };

        cx.notify();

        let weak_self = cx.weak_entity();
        let target_chat_id = chat_id.clone();

        bridge.reload_external_chat(chat_id, provider, cx, move |result, async_cx| {
            let _ = weak_self.update(async_cx, |this, cx| {
                this.reloading_external_chats.remove(&target_chat_id);

                match result {
                    Ok((record, status)) => {
                        this.store.update(cx, |store, cx| {
                            store.apply_external_sync_statuses(vec![status], cx);
                        });

                        let summary = ChatSummary::from(record);

                        this.cached_views.remove(&target_chat_id);
                        this.attach_chat_entry(&summary, cx);

                        if this.active_chat_id.as_ref() == Some(&target_chat_id) {
                            this.sync_composer_for_active_chat(cx);
                        }

                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Success,
                                tr!(cx, "external_sessions.toast_reloaded"),
                                None,
                                cx,
                            );
                        });
                    }
                    Err(err) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "external_sessions.toast_reload_failed"),
                                Some(SharedString::from(err)),
                                cx,
                            );
                        });
                    }
                }

                cx.notify();
            });
        });
    }

    fn dismiss_external_sync(&mut self, chat_id: ChatId, cx: &mut Context<Self>) {
        let bridge = self.store.read(cx).bridge().clone();
        let store_weak = self.store.downgrade();

        bridge.dismiss_external_sync(chat_id, cx, move |result, async_cx| {
            if let Ok(Some(status)) = result {
                let _ = store_weak.update(async_cx, |store, cx| {
                    store.apply_external_sync_statuses(vec![status], cx);
                });
            }
        });
    }

    fn render_external_sync_banner(
        &self,
        sync: &ExternalChatSyncStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let reloading = self.reloading_external_chats.contains(&sync.chat_id);

        let source_name = match sync.source {
            Some(ExternalChatSource::Antigravity) => "Antigravity",
            Some(ExternalChatSource::Claude) => "Claude Code",
            Some(ExternalChatSource::Codex) => "Codex",
            Some(ExternalChatSource::Acp) | None => "External CLI",
        };

        let detail = if let Some(delta) = sync.size_delta_bytes.filter(|&d| d != 0) {
            let formatted = format_byte_delta(delta);

            tr!(
                cx,
                "external_sessions.banner_detail_delta",
                delta = formatted
            )
        } else {
            tr!(cx, "external_sessions.banner_detail_generic")
        };

        let chat_id_reload = sync.chat_id.clone();
        let chat_id_dismiss = sync.chat_id.clone();

        div()
            .debug_selector(|| "external-sync-banner".to_string())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .w_full()
            .px(px(16.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .bg(theme.bg_control)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        Icon::new(IconName::RefreshCw)
                            .size(px(14.0))
                            .color(theme.warn),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(
                                        cx,
                                        "external_sessions.banner_title",
                                        source = source_name
                                    )),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.fg_secondary)
                                    .child(detail),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_shrink_0()
                    .child(
                        div()
                            .debug_selector(|| "external-sync-dismiss-btn".to_string())
                            .child(
                                Button::new(
                                    "external-sync-dismiss",
                                    tr!(cx, "external_sessions.banner_dismiss"),
                                )
                                .size(UiSize::Xs)
                                .ghost()
                                .disabled(reloading)
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.dismiss_external_sync(chat_id_dismiss.clone(), cx);
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .debug_selector(|| "external-sync-reload-btn".to_string())
                            .child(
                                Button::new(
                                    "external-sync-reload",
                                    if reloading {
                                        tr!(cx, "external_sessions.banner_reloading")
                                    } else {
                                        tr!(cx, "external_sessions.banner_reload")
                                    },
                                )
                                .size(UiSize::Xs)
                                .primary()
                                .icon(IconName::RefreshCw)
                                .disabled(reloading)
                                .on_click(cx.listener(
                                    move |this, _ev, _window, cx| {
                                        this.reload_external_chat(chat_id_reload.clone(), cx);
                                    },
                                )),
                            ),
                    ),
            )
    }

    fn prune_hosted_terminals(&mut self, cx: &mut Context<Self>) {
        let live_ids: HashSet<TerminalId> = self
            .store
            .read(cx)
            .terminals()
            .iter()
            .filter(|term| !term.hibernated)
            .map(|term| term.id.clone())
            .collect();

        self.hosted_terminals.retain(|id, _| live_ids.contains(id));

        self.terminal_spawn_errors
            .retain(|id, _| live_ids.contains(id));

        self.pending_terminal_paste
            .retain(|id, _| live_ids.contains(id));
    }

    fn visible_terminal_summary(&self) -> Option<TerminalSummary> {
        if let Some(term) = self.last_slice.active_terminal.as_ref()
            && !term.hibernated
        {
            return Some(term.clone());
        }

        if self
            .last_slice
            .active_chat
            .as_ref()
            .is_some_and(|chat| !chat.hibernated)
            && let Some(drawer) = self.last_slice.active_chat_drawer.as_ref()
            && drawer.is_drawer_open()
            && !drawer.hibernated
        {
            return Some(drawer.clone());
        }

        None
    }

    fn sync_active_terminals(&mut self, cx: &mut Context<Self>) {
        self.prune_hosted_terminals(cx);

        let visible_term = self.visible_terminal_summary();

        let active_tab_id = self
            .last_slice
            .active_terminal
            .as_ref()
            .filter(|term| !term.hibernated)
            .map(|term| term.id.clone());

        if active_tab_id != self.active_terminal_id {
            self.active_terminal_id = active_tab_id.clone();

            if let Some(term_id) = active_tab_id
                && self.hosted_terminals.contains_key(&term_id)
            {
                self.schedule_focus_terminal(term_id, cx);
            }
        }

        if let Some(term) = &visible_term
            && !self.hosted_terminals.contains_key(&term.id)
            && term.state == TerminalRuntimeState::Dormant
            && !self.terminal_spawn_errors.contains_key(&term.id)
        {
            self.spawn_terminal(term.clone(), cx);
        }

        self.sync_terminal_visibility(cx);
        self.sync_drawer_pane(cx);
    }

    fn sync_terminal_visibility(&self, cx: &mut Context<Self>) {
        let visible_id = self.visible_terminal_summary().map(|term| term.id);

        for (id, hosted) in &self.hosted_terminals {
            let is_vis = self.window_visible && visible_id.as_ref() == Some(id);

            hosted.pane.update(cx, |pane, cx| {
                pane.set_visible(is_vis, cx);
            });
        }
    }

    fn sync_drawer_pane(&self, cx: &mut Context<Self>) {
        let show_drawer = self
            .last_slice
            .active_chat
            .as_ref()
            .is_some_and(|chat| !chat.hibernated);

        if show_drawer
            && let Some(drawer) = self.last_slice.active_chat_drawer.as_ref()
            && drawer.is_drawer_open()
            && !drawer.hibernated
        {
            let fallback = tr!(cx, "terminal.default_title");
            let profiles = self.store.read(cx).merged_terminal_profiles();
            let display_title = SharedString::from(drawer.display_title(&profiles, &fallback));

            let profile_icon =
                find_terminal_profile(&profiles, drawer.profile_id.as_ref().map(|id| id.as_str()))
                    .map(|profile| profile.icon);

            let hosted_pane = self
                .hosted_terminals
                .get(&drawer.id)
                .map(|entry| entry.pane.clone());

            let spawn_error = self.terminal_spawn_errors.get(&drawer.id).cloned();

            self.terminal_drawer_pane.update(cx, |pane, cx| {
                pane.sync(
                    Some(drawer.clone()),
                    display_title,
                    profile_icon,
                    hosted_pane,
                    spawn_error,
                    cx,
                );
            });
        } else {
            self.terminal_drawer_pane.update(cx, |pane, cx| {
                pane.sync(
                    None,
                    SharedString::new_static("Terminal"),
                    None,
                    None,
                    None,
                    cx,
                );
            });
        }
    }

    fn schedule_focus_terminal(&self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        let weak_self = cx.weak_entity();
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let Some(this) = weak_self.upgrade() else {
                return;
            };

            let focus_handle = {
                let view = this.read(cx);

                if view.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                let Some(hosted) = view.hosted_terminals.get(&terminal_id) else {
                    return;
                };

                hosted.pane.read(cx).focus_handle(cx)
            };

            let _ = window_handle.update(cx, |_root, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });
    }

    fn spawn_terminal(&mut self, summary: TerminalSummary, cx: &mut Context<Self>) {
        #[cfg(test)]
        if !self.allow_local_pty_spawn {
            return;
        }

        self.terminal_spawn_errors.remove(&summary.id);

        self.store.update(cx, |store, cx| {
            store.set_terminal_runtime_state(
                &summary.id,
                TerminalRuntimeState::Spawning,
                None,
                None,
                cx,
            );
        });

        let (registry, data_dir, profile, config, term_theme, labels, shell_integration) = {
            let store = self.store.read(cx);
            let bridge = store.bridge();
            let registry = bridge.ensure_terminal_registry(cx);
            let data_dir = bridge.data_dir().map(PathBuf::from);
            let profile = resolve_profile_for_terminal(store, summary.profile_id.as_ref());

            let ws_root = store
                .workspaces()
                .iter()
                .find(|ws| ws.id == summary.workspace_id)
                .map(|ws| ws.root_path.as_str());

            let config = build_terminal_config(store, ws_root);
            let term_theme = build_terminal_theme(store, summary.profile_id.as_ref(), cx.theme());
            let labels = build_terminal_action_labels(cx);
            let shell_integration = store.preferences().terminal.shell_integration;

            (
                registry,
                data_dir,
                profile,
                config,
                term_theme,
                labels,
                shell_integration,
            )
        };

        let shell_cmd = profile
            .as_ref()
            .map(|p| p.command.clone())
            .filter(|cmd| !cmd.trim().is_empty())
            .or_else(|| (!summary.shell.trim().is_empty()).then(|| summary.shell.clone()));

        let args = profile.as_ref().map(|p| p.args.clone()).unwrap_or_default();

        let env: Vec<(String, String)> = profile
            .as_ref()
            .map(|p| p.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();

        let starting_title = profile.as_ref().map(|p| p.name.clone());
        let (wake_hook, wake_signal, wake_rx) = create_wake_hook();
        let token = registry.begin_spawn(&summary.id);

        let session_config = SessionConfig {
            shell: shell_cmd,
            args,
            cwd: (!summary.cwd.trim().is_empty()).then(|| summary.cwd.clone()),
            env,
            starting_title,
            size: PtySize::default(),
            palette: term_theme.palette,
            cursor_shape: config.cursor_shape,
            command_blocks: config.command_blocks,
            shell_integration,
            data_dir,
            visible: true,
            wake: Some(wake_hook),
            ..SessionConfig::default()
        };

        let term_id = summary.id.clone();
        let workspace_id = summary.workspace_id.clone();
        let profile_id = summary.profile_id.clone();
        let bg_id = term_id.clone();
        let bg_registry = Arc::clone(&registry);

        let bg_task = cx
            .background_executor()
            .spawn(async move { bg_registry.spawn_local_for(bg_id, token, session_config) });

        cx.spawn(async move |this, cx| {
            let result = bg_task.await;

            let _ = this.update(cx, |this, cx| {
                let still_valid = this
                    .store
                    .read(cx)
                    .terminal_by_id(&term_id)
                    .is_some_and(|term| !term.hibernated);

                match result {
                    Ok(Some((session, events))) if still_valid => {
                        this.mount_terminal_session(
                            term_id,
                            workspace_id,
                            profile_id,
                            session,
                            events,
                            Some((wake_signal, wake_rx)),
                            config,
                            term_theme,
                            labels,
                            cx,
                        );
                    }
                    Ok(Some((session, _))) => {
                        session.shutdown();
                    }
                    Ok(None) => {}
                    Err(err) => {
                        let msg = err.to_string();

                        this.terminal_spawn_errors
                            .insert(term_id.clone(), msg.clone());

                        this.store.update(cx, |store, cx| {
                            store.set_terminal_runtime_state(
                                &term_id,
                                TerminalRuntimeState::Exited(None),
                                None,
                                None,
                                cx,
                            );
                        });

                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "terminal.spawn_failed"),
                                Some(SharedString::from(msg)),
                                cx,
                            );
                        });

                        this.sync_drawer_pane(cx);

                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn mount_terminal_session(
        &mut self,
        terminal_id: TerminalId,
        workspace_id: WorkspaceId,
        profile_id: Option<TerminalProfileId>,
        session: TerminalSession,
        events: mpsc::UnboundedReceiver<TerminalEvent>,
        wake: Option<(WakeSignal, WakeReceiver)>,
        config: TerminalConfig,
        term_theme: TerminalTheme,
        labels: TerminalActionLabels,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalPane> {
        let uses_conpty = session.uses_conpty();
        let initial_frame = session.latest_frame();
        let grid = (initial_frame.cols, initial_frame.rows);

        // Register test-injected sessions so hibernation, diagnostics, and window close cover them.
        if let Some(registry) = self.store.read(cx).bridge().terminal_registry()
            && registry.get(&terminal_id).is_none()
        {
            registry.insert_session(terminal_id.clone(), session.clone());
        }

        let pane =
            cx.new(|cx| TerminalPane::new(session, events, wake, config, term_theme, labels, cx));

        let event_term_id = terminal_id.clone();

        let sub = cx.subscribe(&pane, move |this, _pane, event, cx| {
            this.handle_terminal_pane_event(&event_term_id, event, cx);
        });

        self.hosted_terminals.insert(
            terminal_id.clone(),
            HostedTerminal {
                pane: pane.clone(),
                profile_id,
                workspace_id,
                _sub: sub,
            },
        );

        self.terminal_spawn_errors.remove(&terminal_id);

        self.store.update(cx, |store, cx| {
            store.set_terminal_runtime_state(
                &terminal_id,
                TerminalRuntimeState::Running,
                Some(uses_conpty),
                Some(grid),
                cx,
            );
        });

        if let Some(pending_cmd) = self.pending_terminal_paste.remove(&terminal_id) {
            pane.read(cx).paste_command_without_executing(&pending_cmd);
        }

        self.sync_terminal_visibility(cx);
        self.sync_drawer_pane(cx);

        if self
            .visible_terminal_summary()
            .is_some_and(|term| term.id == terminal_id)
        {
            self.schedule_focus_terminal(terminal_id, cx);
        }

        cx.notify();

        pane
    }

    fn clear_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if let Some(hosted) = self.hosted_terminals.get(terminal_id) {
            hosted.pane.update(cx, |pane, cx| {
                pane.clear_terminal(cx);
            });
        }
    }

    fn restart_terminal(&mut self, terminal_id: &TerminalId, cx: &mut Context<Self>) {
        if let Some(registry) = self.store.read(cx).bridge().terminal_registry() {
            registry.remove_and_shutdown(terminal_id);
        }

        self.hosted_terminals.remove(terminal_id);
        self.terminal_spawn_errors.remove(terminal_id);

        self.store.update(cx, |store, cx| {
            store.set_terminal_runtime_state(
                terminal_id,
                TerminalRuntimeState::Dormant,
                None,
                None,
                cx,
            );
        });

        if let Some(summary) = self.store.read(cx).terminal_by_id(terminal_id).cloned()
            && !summary.hibernated
        {
            self.spawn_terminal(summary, cx);
        }

        self.sync_drawer_pane(cx);

        cx.notify();
    }

    fn propagate_terminal_preferences(&self, cx: &mut Context<Self>) {
        let updates: Vec<(Entity<TerminalPane>, TerminalConfig, TerminalTheme)> = {
            let store = self.store.read(cx);
            let ui_theme = cx.theme();

            self.hosted_terminals
                .values()
                .map(|hosted| {
                    let ws_root = store
                        .workspaces()
                        .iter()
                        .find(|ws| ws.id == hosted.workspace_id)
                        .map(|ws| ws.root_path.as_str());

                    let config = build_terminal_config(store, ws_root);
                    let theme = build_terminal_theme(store, hosted.profile_id.as_ref(), ui_theme);

                    (hosted.pane.clone(), config, theme)
                })
                .collect()
        };

        for (pane, config, theme) in updates {
            pane.update(cx, |pane, cx| {
                pane.set_config(config, cx);
                pane.set_theme(theme, cx);
            });
        }
    }

    fn propagate_terminal_themes(&self, cx: &mut Context<Self>) {
        let updates: Vec<(Entity<TerminalPane>, TerminalTheme)> = {
            let store = self.store.read(cx);
            let ui_theme = cx.theme();

            self.hosted_terminals
                .values()
                .map(|hosted| {
                    let theme = build_terminal_theme(store, hosted.profile_id.as_ref(), ui_theme);

                    (hosted.pane.clone(), theme)
                })
                .collect()
        };

        for (pane, theme) in updates {
            pane.update(cx, |pane, cx| {
                pane.set_theme(theme, cx);
            });
        }
    }

    fn propagate_terminal_labels(&self, cx: &mut Context<Self>) {
        let labels = build_terminal_action_labels(cx);

        let panes: Vec<Entity<TerminalPane>> = self
            .hosted_terminals
            .values()
            .map(|hosted| hosted.pane.clone())
            .collect();

        for pane in panes {
            let labels_clone = labels.clone();

            pane.update(cx, |pane, cx| {
                pane.set_labels(labels_clone, cx);
            });
        }
    }

    fn handle_terminal_drawer_action(
        &mut self,
        action: &TerminalDrawerAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            TerminalDrawerAction::Promote(term_id) => {
                let term_id = term_id.clone();

                let result = self.store.update(cx, |store, cx| {
                    store.promote_terminal_drawer_to_tab(&term_id, cx)
                });

                if let Err(err) = result {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "terminal.promote_failed"),
                            Some(err.to_string().into()),
                            cx,
                        );
                    });
                }
            }
            TerminalDrawerAction::Clear(term_id) => {
                self.clear_terminal(term_id, cx);
            }
            TerminalDrawerAction::Restart(term_id) => {
                self.restart_terminal(term_id, cx);
            }
            TerminalDrawerAction::Minimize(chat_id) => {
                let chat_id = chat_id.clone();

                self.store.update(cx, |store, cx| {
                    store.minimize_chat_drawer(&chat_id, cx);
                });
            }
            TerminalDrawerAction::Close(chat_id) => {
                let chat_id = chat_id.clone();

                let result = self
                    .store
                    .update(cx, |store, cx| store.close_chat_drawer(&chat_id, cx));

                if let Err(err) = result {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Close failed",
                            Some(err.to_string().into()),
                            cx,
                        );
                    });
                }
            }
        }
    }

    fn handle_terminal_pane_event(
        &mut self,
        terminal_id: &TerminalId,
        event: &TerminalPaneEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            TerminalPaneEvent::TitleChanged(title) => {
                let title = title.clone();

                self.store.update(cx, |store, cx| {
                    store.update_terminal_osc_meta(terminal_id, Some(title), None, cx);
                });
            }
            TerminalPaneEvent::CwdChanged(cwd) => {
                let cwd = cwd.clone();

                self.store.update(cx, |store, cx| {
                    store.update_terminal_osc_meta(terminal_id, None, Some(cwd), cx);
                });
            }
            TerminalPaneEvent::BusyChanged(busy) => {
                let went_idle = self.store.update(cx, |store, cx| {
                    store.set_terminal_busy(terminal_id, *busy, cx)
                });

                if went_idle
                    && self
                        .last_slice
                        .active_chat_drawer
                        .as_ref()
                        .is_some_and(|drawer| &drawer.id == terminal_id)
                {
                    self.refresh_active_git_branch(cx);
                }
            }
            TerminalPaneEvent::Exited(code) => {
                self.store.update(cx, |store, cx| {
                    store.set_terminal_runtime_state(
                        terminal_id,
                        TerminalRuntimeState::Exited(*code),
                        None,
                        None,
                        cx,
                    );
                });
            }
            TerminalPaneEvent::OpenLink(LinkTarget::Url(url)) => {
                if let Some(local) = parse_file_uri_to_local_path(url) {
                    cx.open_with_system(&local_path_to_native_path_buf(&local));
                } else {
                    cx.open_url(url);
                }
            }
            TerminalPaneEvent::OpenLink(LinkTarget::WorkspaceFile { path, .. }) => {
                cx.open_with_system(path);
            }
            TerminalPaneEvent::AskAgent {
                command,
                cwd,
                exit_code,
                output,
            } => {
                let markdown = format_terminal_context_for_agent(
                    command.as_deref(),
                    cwd.as_deref(),
                    *exit_code,
                    output,
                );

                let target_chat = self.store.read(cx).find_ask_agent_target_chat(terminal_id);

                if let Some(chat_id) = target_chat {
                    self.store.update(cx, |store, cx| {
                        store.select_chat(&chat_id, cx);
                    });

                    let composer = self.composer.clone();
                    let focus_handle = composer.read(cx).input_focus_handle(cx);
                    let window_handle = self.window_handle;

                    composer.update(cx, |composer, cx| {
                        composer.append_markdown(&markdown, None, cx);
                    });

                    cx.defer(move |cx| {
                        let _ = window_handle.update(cx, |_root, window, cx| {
                            window.notify_text_input_changed(&focus_handle);
                            window.focus(&focus_handle, cx);
                        });
                    });

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Success,
                            tr!(cx, "terminal.ask_agent_inserted_toast"),
                            None,
                            cx,
                        );
                    });
                } else {
                    cx.write_to_clipboard(ClipboardItem::new_string(markdown));

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Info,
                            tr!(cx, "terminal.ask_agent_copied_toast"),
                            None,
                            cx,
                        );
                    });
                }
            }
            TerminalPaneEvent::ZoomIn => {
                let next = self
                    .store
                    .read(cx)
                    .preferences()
                    .terminal
                    .font_size
                    .saturating_add(1)
                    .min(24);

                self.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            font_size: Some(next),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
            TerminalPaneEvent::ZoomOut => {
                let next = self
                    .store
                    .read(cx)
                    .preferences()
                    .terminal
                    .font_size
                    .saturating_sub(1)
                    .max(10);

                self.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            font_size: Some(next),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
            TerminalPaneEvent::ZoomReset => {
                self.store.update(cx, |store, cx| {
                    store.patch_terminal_preferences(
                        TerminalPreferencesPatch {
                            font_size: Some(13),
                            ..TerminalPreferencesPatch::default()
                        },
                        cx,
                    );
                });
            }
            TerminalPaneEvent::DesktopNotification { title, body } => {
                let title = title.clone();
                let detail = (!body.is_empty()).then(|| SharedString::from(body.clone()));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(ToastTone::Info, title, detail, cx);
                });
            }
            TerminalPaneEvent::Bell
            | TerminalPaneEvent::ProgressReport(_)
            | TerminalPaneEvent::ClearRequested => {}
        }
    }

    fn request_close_hibernated_terminal(
        &mut self,
        terminal_id: TerminalId,
        display_title: String,
        cx: &mut Context<Self>,
    ) {
        let confirm_close = self.store.read(cx).preferences().confirm_before_close_tab;

        if confirm_close {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_terminal(terminal_id, display_title, false, cx);
            });

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.close_terminal_tab(&terminal_id, cx));

        if let Err(err) = result {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    "Close failed",
                    Some(err.to_string().into()),
                    cx,
                );
            });
        }
    }

    fn render_active_terminal(
        &self,
        term: &TerminalSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        if let Some(hosted) = self.hosted_terminals.get(&term.id) {
            return div()
                .debug_selector({
                    let id = term.id.clone();

                    move || format!("active-terminal-stage:{}", id.as_str())
                })
                .size_full()
                .overflow_hidden()
                .child(PaneSlot::fill(hosted.pane.clone()))
                .into_any_element();
        }

        if let Some(err) = self.terminal_spawn_errors.get(&term.id) {
            let term_id = term.id.clone();
            let overlays = self.overlays.clone();

            return div()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.0))
                .size_full()
                .p(px(28.0))
                .child(
                    Card::new().padding(20.0).child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(10.0))
                            .max_w(px(460.0))
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .size(px(22.0))
                                    .color(theme.danger),
                            )
                            .child(
                                div()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.fg_primary)
                                    .child(tr!(cx, "terminal.spawn_failed")),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.fg_muted)
                                    .child(err.clone()),
                            )
                            .child(
                                Button::new("terminal-retry-spawn", tr!(cx, "terminal.restart"))
                                    .primary()
                                    .icon(IconName::RotateCcw)
                                    .on_click(move |_ev, _window, cx| {
                                        overlays.update(cx, |overlays, cx| {
                                            overlays.request_terminal_restart(term_id.clone(), cx);
                                        });
                                    }),
                            ),
                    ),
                )
                .into_any_element();
        }

        div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .size_full()
            .text_size(px(13.0))
            .text_color(theme.fg_muted)
            .child(
                TerminalCaretIndicator::new("terminal-spawning-caret")
                    .size(px(16.0))
                    .color(theme.fg_muted),
            )
            .child(tr!(cx, "terminal.spawning"))
            .into_any_element()
    }

    fn render_hibernated_terminal(
        &self,
        term: &TerminalSummary,
        workspace: Option<&WorkspaceConfig>,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let term_id_resume = term.id.clone();
        let term_id_close = term.id.clone();
        let profiles = self.store.read(cx).merged_terminal_profiles();
        let fallback_title = tr!(cx, "terminal.default_title");
        let display_title = term.display_title(&profiles, &fallback_title);
        let title_for_close = display_title.clone();

        let profile_label =
            find_terminal_profile(&profiles, term.profile_id.as_ref().map(|id| id.as_str())).map(
                |profile| {
                    (
                        profile.name.clone(),
                        terminal_profile_icon(Some(profile.icon)),
                    )
                },
            );

        let store_resume = self.store.clone();
        let this_close = cx.entity().clone();

        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .size_full()
            .p(px(28.0))
            .child(
                div()
                    .debug_selector(|| "hibernated-terminal-card".to_string())
                    .w_full()
                    .max_w(px(460.0))
                    .child(
                        Card::new().padding(24.0).child(
                            div()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap(px(14.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(44.0))
                                        .rounded_full()
                                        .bg(theme.bg_control)
                                        .child(
                                            Icon::new(
                                                profile_label
                                                    .as_ref()
                                                    .map_or(IconName::Terminal, |(_, icon)| *icon),
                                            )
                                            .size(px(20.0))
                                            .color(theme.fg_secondary),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .text_size(px(16.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.fg_primary)
                                                .child(tr!(cx, "terminal.hibernated_title")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .text_color(theme.fg_secondary)
                                                .child(display_title),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(theme.fg_muted)
                                                .child(tr!(cx, "terminal.hibernated_subtitle")),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .when_some(profile_label, |row, (name, _)| {
                                            row.child(Badge::new(name).tone(UiTone::Neutral))
                                        })
                                        .when_some(workspace, |row, ws| {
                                            row.child(
                                                Badge::new(ws.name.clone()).tone(UiTone::Neutral),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            Button::new(
                                                "hibernated-terminal-resume-btn",
                                                tr!(cx, "terminal.resume"),
                                            )
                                            .primary()
                                            .icon(IconName::Play)
                                            .on_click(
                                                move |_event, _window, cx| {
                                                    store_resume.update(cx, |store, cx| {
                                                        store.resume_terminal(&term_id_resume, cx);
                                                    });
                                                },
                                            ),
                                        )
                                        .child(
                                            Button::new(
                                                "hibernated-terminal-close-btn",
                                                tr!(cx, "terminal.close_tab"),
                                            )
                                            .outline()
                                            .icon(IconName::X)
                                            .on_click(
                                                move |_event, _window, cx| {
                                                    let term_id = term_id_close.clone();
                                                    let title = title_for_close.clone();

                                                    this_close.update(cx, |this, cx| {
                                                        this.request_close_hibernated_terminal(
                                                            term_id, title, cx,
                                                        );
                                                    });
                                                },
                                            ),
                                        ),
                                ),
                        ),
                    ),
            )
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
            chat_column = chat_column.child(self.render_external_sync_banner(sync, cx));
        }

        if let Some(pane) = chat_view.clone() {
            let stage = div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .child(PaneSlot::fill(pane))
                .child(PaneSlot::overlay_left(
                    self.minimap.clone(),
                    px(MINIMAP_OVERLAY_WIDTH_PX),
                ));

            chat_column = chat_column.child(stage);
        } else {
            chat_column = chat_column.child(div().flex_1().min_h_0());
        }

        if let Some(pane) = chat_view {
            let pane_ref = pane.read(cx);
            let slots = pane_ref.slots();

            let active_subagents: Vec<SubagentSummary> = slots
                .subagents
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|item| item.status.is_active())
                .cloned()
                .collect();

            let active_tasks: Vec<BackgroundTask> = slots
                .background_tasks
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|task| is_background_task_active(task.status))
                .cloned()
                .collect();

            let attention_subagents: HashSet<SubagentId> = slots
                .pending_permissions
                .iter()
                .filter_map(|p| p.subagent_id.clone())
                .chain(
                    slots
                        .pending_questions
                        .as_deref()
                        .unwrap_or(&[])
                        .iter()
                        .filter_map(|q| q.subagent_id.clone()),
                )
                .collect();

            let subagents_docked = pane_ref.is_subagents_docked();
            let main_idle = !slots.phase.is_working();

            if (subagents_docked && !active_subagents.is_empty()) || !active_tasks.is_empty() {
                chat_column = chat_column.child(self.render_running_items_tray(
                    &chat.chat_id,
                    &active_subagents,
                    &active_tasks,
                    &attention_subagents,
                    main_idle,
                    cx,
                ));
            }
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

        let drawer_open = self
            .last_slice
            .active_chat_drawer
            .as_ref()
            .is_some_and(|drawer| drawer.is_drawer_open() && !drawer.hibernated);

        if !drawer_open {
            return div()
                .flex()
                .flex_col()
                .size_full()
                .overflow_hidden()
                .child(chat_column);
        }

        let max_height = (f32::from(window.bounds().size.height) * 0.70)
            .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, 900.0);

        let drawer_height = (self.last_slice.terminal_drawer_height as f32)
            .clamp(MIN_TERMINAL_DRAWER_HEIGHT as f32, max_height);

        let store_resize = self.store.clone();

        div()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .child(chat_column)
            .child(
                ResizableSplit::vertical(
                    "terminal-drawer-split",
                    drawer_height,
                    MIN_TERMINAL_DRAWER_HEIGHT as f32,
                    max_height,
                    DEFAULT_TERMINAL_DRAWER_HEIGHT as f32,
                )
                .direction(SplitDirection::Reverse)
                .on_resize(move |next_height, _window, cx| {
                    store_resize.update(cx, |store, cx| {
                        store.set_terminal_drawer_height(next_height.round() as u32, cx);
                    });
                }),
            )
            .child(PaneSlot::height(
                self.terminal_drawer_pane.clone(),
                px(drawer_height),
            ))
    }

    fn open_subagent_sheet(
        &mut self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut Context<Self>,
    ) {
        self.background_task_sheet = None;

        self.open_subagent_by_chat
            .insert(chat_id.clone(), subagent_id.clone());

        if let Some((existing_chat_id, sheet, _)) = &self.subagent_sheet
            && existing_chat_id == &chat_id
        {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.switch_subagent(subagent_id, cx);
            });

            self.schedule_focus_subagent_sheet(&sheet, cx);

            cx.notify();

            return;
        }

        let (all_subagents, pending_permissions, pending_questions, pending_url_elicitations) =
            if let Some(entry) = self.cached_views.get(&chat_id) {
                let slots = entry.pane.read(cx).slots();

                (
                    slots.subagents.clone().unwrap_or_default(),
                    slots.pending_permissions.clone(),
                    slots.pending_questions.clone().unwrap_or_default(),
                    slots.pending_url_elicitations.clone().unwrap_or_default(),
                )
            } else {
                (Vec::new(), Vec::new(), Vec::new(), Vec::new())
            };

        let workspace_name = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| SharedString::from(ws.name.clone()))
            .unwrap_or_else(|| SharedString::from("Workspace"));

        let workspace_root = self
            .last_slice
            .active_workspace
            .as_ref()
            .map(|ws| SharedString::from(ws.root_path.clone()));

        let bridge = self.store.read(cx).bridge().clone();
        let image_loader = Some(bridge.image_byte_loader());
        let chat_width = self.last_slice.chat_width;
        let frame_rate_limit = self.last_slice.frame_rate_limit;
        let window_visible = self.window_visible;
        let sheet_chat_id = chat_id.clone();

        let sheet = cx.new(|cx| {
            SubagentSheet::new(
                SubagentSheetInit {
                    bridge,
                    chat_id: sheet_chat_id.clone(),
                    subagent_id,
                    workspace_name,
                    workspace_root,
                    image_loader,
                    chat_width,
                    frame_rate_limit,
                    window_visible,
                    all_subagents,
                    pending_permissions,
                    pending_questions,
                    pending_url_elicitations,
                },
                cx,
            )
        });

        let event_chat_id = chat_id.clone();

        let sub = cx.subscribe(&sheet, move |this, _sheet, event, cx| {
            this.handle_subagent_sheet_event(event_chat_id.clone(), event, cx);
        });

        self.schedule_focus_subagent_sheet(&sheet, cx);

        self.subagent_sheet = Some((chat_id, sheet, sub));

        cx.notify();
    }

    fn close_subagent_sheet(
        &mut self,
        forget_for_chat: bool,
        restore_composer_focus: bool,
        cx: &mut Context<Self>,
    ) {
        let Some((chat_id, _, _)) = self.subagent_sheet.take() else {
            return;
        };

        if forget_for_chat {
            self.open_subagent_by_chat.remove(&chat_id);
        }

        if restore_composer_focus {
            self.schedule_focus_composer(cx);
        }

        cx.notify();
    }

    fn sync_subagent_sheet_for_active_chat(
        &mut self,
        chat_id: &ChatId,
        chat_width: ChatWidthPreference,
        cx: &mut Context<Self>,
    ) {
        if let Some((sheet_chat_id, _, _)) = &self.background_task_sheet
            && sheet_chat_id != chat_id
        {
            self.background_task_sheet = None;
        }

        if self
            .subagent_sheet
            .as_ref()
            .is_some_and(|(open_chat_id, _, _)| open_chat_id != chat_id)
        {
            self.subagent_sheet = None;
        }

        if let Some((_, sheet, _)) = &self.subagent_sheet {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.set_chat_width(chat_width, cx);
            });
        } else if let Some(saved_subagent_id) = self.open_subagent_by_chat.get(chat_id).cloned() {
            self.open_subagent_sheet(chat_id.clone(), saved_subagent_id, cx);
        }
    }

    fn schedule_focus_subagent_sheet(&self, sheet: &Entity<SubagentSheet>, cx: &mut Context<Self>) {
        let focus_handle = sheet.focus_handle(cx);
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let _ = window_handle.update(cx, |_root, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });
    }

    fn stop_subagent_for_chat(
        &mut self,
        chat_id: ChatId,
        subagent_id: SubagentId,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).bridge().clone();
        let weak = cx.weak_entity();
        let target_chat_id = chat_id.clone();

        bridge.stop_subagent(chat_id, subagent_id, cx, move |outcome, async_cx| {
            let _ = weak.update(async_cx, |this, cx| {
                if let Some((sheet_chat_id, sheet, _)) = &this.subagent_sheet
                    && sheet_chat_id == &target_chat_id
                {
                    let sheet = sheet.clone();

                    sheet.update(cx, |sheet, cx| {
                        sheet.mark_stop_finished(cx);
                    });
                }

                match outcome {
                    Ok(SubagentStopOutcome::Stopped) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Info,
                                tr!(cx, "subagent.stopped_toast"),
                                None,
                                cx,
                            );
                        });
                    }
                    Ok(SubagentStopOutcome::NotRunning) => {}
                    Ok(SubagentStopOutcome::Unsupported) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Warning,
                                tr!(cx, "subagent.stop_unsupported_toast"),
                                None,
                                cx,
                            );
                        });
                    }
                    Err(err) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "subagent.stop_failed_toast"),
                                Some(SharedString::from(err)),
                                cx,
                            );
                        });
                    }
                }
            });
        });
    }

    fn handle_subagent_sheet_event(
        &mut self,
        chat_id: ChatId,
        event: &SubagentSheetEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            SubagentSheetEvent::Close => {
                self.close_subagent_sheet(true, true, cx);
            }
            SubagentSheetEvent::SubagentChanged(next_id) => {
                self.open_subagent_by_chat.insert(chat_id, next_id.clone());
            }
            SubagentSheetEvent::SubagentRebound {
                from_subagent_id,
                to_subagent_id,
            } => {
                if self.open_subagent_by_chat.get(&chat_id) == Some(from_subagent_id) {
                    self.open_subagent_by_chat
                        .insert(chat_id, to_subagent_id.clone());
                }
            }
            SubagentSheetEvent::StopSubagent(subagent_id) => {
                self.stop_subagent_for_chat(chat_id, subagent_id.clone(), cx);
            }
            SubagentSheetEvent::OpenBackgroundTask(task_id) => {
                self.open_background_task_sheet(chat_id, task_id.clone(), cx);
            }
            SubagentSheetEvent::StopBackgroundTask(task_id) => {
                self.stop_background_task_for_chat(chat_id, task_id.clone(), cx);
            }
            SubagentSheetEvent::CopyText(text) => {
                self.handle_chat_view_event(&ChatViewEvent::CopyText(text.clone()), cx);
            }
            SubagentSheetEvent::QuoteSelection(text) => {
                self.close_subagent_sheet(true, false, cx);
                self.handle_chat_view_event(&ChatViewEvent::QuoteSelection(text.clone()), cx);
            }
            SubagentSheetEvent::SendToTerminal(command) => {
                self.close_subagent_sheet(true, false, cx);
                self.handle_chat_view_event(&ChatViewEvent::SendToTerminal(command.clone()), cx);
            }
            SubagentSheetEvent::AddFileReference(path) => {
                self.handle_chat_view_event(&ChatViewEvent::AddFileReference(path.clone()), cx);
            }
            SubagentSheetEvent::OpenUrl(url) => {
                self.handle_chat_view_event(&ChatViewEvent::OpenUrl(url.clone()), cx);
            }
            SubagentSheetEvent::OpenFile(path) => {
                self.handle_chat_view_event(&ChatViewEvent::OpenFile(path.clone()), cx);
            }
            SubagentSheetEvent::RevealFile(path) => {
                self.handle_chat_view_event(&ChatViewEvent::RevealFile(path.clone()), cx);
            }
            SubagentSheetEvent::OpenImageLightbox(req) => {
                self.handle_chat_view_event(&ChatViewEvent::OpenImageLightbox(req.clone()), cx);
            }
            SubagentSheetEvent::OpenMermaidLightbox(req) => {
                self.handle_chat_view_event(&ChatViewEvent::OpenMermaidLightbox(req.clone()), cx);
            }
            SubagentSheetEvent::RespondPermission {
                request_id,
                decision,
            } => {
                let result = self.store.read(cx).bridge().respond_permission(
                    &chat_id,
                    request_id,
                    decision.clone(),
                );

                if let Err(err) = result {
                    if let Some((_, sheet, _)) = &self.subagent_sheet {
                        let sheet = sheet.clone();
                        let req = request_id.clone();

                        sheet.update(cx, |sheet, cx| {
                            sheet.clear_permission_submitting(&req, cx);
                        });
                    }

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Failed to submit approval",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
            SubagentSheetEvent::RespondQuestion {
                request_id,
                decision,
            } => {
                let result = self.store.read(cx).bridge().respond_question(
                    &chat_id,
                    request_id,
                    decision.clone(),
                );

                if let Err(err) = result {
                    if let Some((_, sheet, _)) = &self.subagent_sheet {
                        let sheet = sheet.clone();
                        let req = request_id.clone();

                        sheet.update(cx, |sheet, cx| {
                            sheet.clear_question_submitting(&req, cx);
                        });
                    }

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Failed to submit response",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
            SubagentSheetEvent::RespondUrl {
                request_id,
                decision,
            } => {
                let result = self
                    .store
                    .read(cx)
                    .bridge()
                    .respond_url(&chat_id, request_id, *decision);

                if let Err(err) = result {
                    if let Some((_, sheet, _)) = &self.subagent_sheet {
                        let sheet = sheet.clone();
                        let req = request_id.clone();

                        sheet.update(cx, |sheet, cx| {
                            sheet.clear_url_submitting(&req, cx);
                        });
                    }

                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Failed to respond to link request",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
        }
    }

    fn resolve_background_task_for_chat(
        &self,
        chat_id: &ChatId,
        task_id: &BackgroundTaskId,
        cx: &App,
    ) -> Option<BackgroundTask> {
        if let Some(entry) = self.cached_views.get(chat_id) {
            let pane = entry.pane.read(cx);

            if let Some(task) = pane
                .slots()
                .background_tasks
                .as_deref()
                .and_then(|list| list.iter().find(|t| t.task_id == *task_id).cloned())
            {
                return Some(task);
            }

            if let Some(task) = pane.items().iter().rev().find_map(|item| match item {
                TranscriptItem::BackgroundTask(bt) if bt.task_id == *task_id => {
                    Some(bt.to_background_task())
                }
                _ => None,
            }) {
                return Some(task);
            }
        }

        if let Some((sheet_chat_id, sheet, _)) = &self.subagent_sheet
            && sheet_chat_id == chat_id
        {
            let sub_pane = sheet.read(cx).chat_view().read(cx);

            if let Some(task) = sub_pane.items().iter().rev().find_map(|item| match item {
                TranscriptItem::BackgroundTask(bt) if bt.task_id == *task_id => {
                    Some(bt.to_background_task())
                }
                _ => None,
            }) {
                return Some(task);
            }
        }

        None
    }

    fn load_inline_background_task_output(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let Some(pane_weak) = self
            .cached_views
            .get(&chat_id)
            .map(|entry| entry.pane.downgrade())
        else {
            return;
        };

        let Some(task) = self.resolve_background_task_for_chat(&chat_id, &task_id, cx) else {
            let _ = pane_weak.update(cx, |pane, cx| {
                pane.set_background_task_output(task_id, None, cx);
            });

            return;
        };

        let bridge = self.store.read(cx).bridge().clone();
        let target_id = task_id.clone();

        bridge.read_background_task_output(chat_id, task, cx, move |snapshot, async_cx| {
            let combined: String = snapshot
                .chunks
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");

            let output = (!combined.trim().is_empty()).then(|| SharedString::from(combined));

            let _ = pane_weak.update(async_cx, |pane, cx| {
                pane.set_background_task_output(target_id, output, cx);
            });
        });
    }

    fn schedule_focus_background_task_sheet(
        &self,
        sheet: &Entity<BackgroundTaskSheet>,
        cx: &mut Context<Self>,
    ) {
        let focus_handle = sheet.focus_handle(cx);
        let window_handle = self.window_handle;

        cx.defer(move |cx| {
            let _ = window_handle.update(cx, |_root, window, cx| {
                window.focus(&focus_handle, cx);
            });
        });
    }

    fn open_background_task_sheet(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let Some(task) = self.resolve_background_task_for_chat(&chat_id, &task_id, cx) else {
            return;
        };

        self.subagent_sheet = None;

        if let Some((existing_chat_id, sheet, _)) = &self.background_task_sheet
            && existing_chat_id == &chat_id
        {
            let sheet = sheet.clone();

            sheet.update(cx, |sheet, cx| {
                sheet.switch_task(task, cx);
            });

            self.schedule_focus_background_task_sheet(&sheet, cx);

            cx.notify();

            return;
        }

        let bridge = self.store.read(cx).bridge().clone();
        let output_loader: BackgroundTaskOutputLoader =
            Rc::new(move |chat_id, task, cx, on_loaded| {
                bridge.read_background_task_output(chat_id, task, cx, on_loaded);
            });
        let window_visible = self.window_visible;
        let event_chat_id = chat_id.clone();

        let sheet = cx.new(|cx| {
            BackgroundTaskSheet::new(output_loader, chat_id.clone(), task, window_visible, cx)
        });

        let sub = cx.subscribe(&sheet, move |this, _sheet, event, cx| {
            this.handle_background_task_sheet_event(event_chat_id.clone(), event, cx);
        });

        self.schedule_focus_background_task_sheet(&sheet, cx);

        self.background_task_sheet = Some((chat_id, sheet, sub));

        cx.notify();
    }

    fn handle_background_task_sheet_event(
        &mut self,
        chat_id: ChatId,
        event: &BackgroundTaskSheetEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            BackgroundTaskSheetEvent::Close => {
                self.background_task_sheet = None;

                cx.notify();
            }
            BackgroundTaskSheetEvent::StopTask(task_id) => {
                self.stop_background_task_for_chat(chat_id, task_id.clone(), cx);
            }
            BackgroundTaskSheetEvent::CopyCommand(cmd) => {
                cx.write_to_clipboard(ClipboardItem::new_string(cmd.to_string()));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "background_task.command_copied"),
                        None,
                        cx,
                    );
                });
            }
        }
    }

    fn stop_background_task_for_chat(
        &mut self,
        chat_id: ChatId,
        task_id: BackgroundTaskId,
        cx: &mut Context<Self>,
    ) {
        let bridge = self.store.read(cx).bridge().clone();
        let weak_self = cx.weak_entity();
        let target_chat = chat_id.clone();

        bridge.stop_background_task(chat_id, task_id, cx, move |outcome, async_cx| {
            let _ = weak_self.update(async_cx, |this, cx| {
                if let Some((sheet_chat_id, sheet, _)) = &this.background_task_sheet
                    && sheet_chat_id == &target_chat
                {
                    let sheet = sheet.clone();

                    sheet.update(cx, |sheet, cx| {
                        sheet.mark_stop_finished(cx);
                    });
                }

                match outcome {
                    Ok(SubagentStopOutcome::Stopped) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Success,
                                tr!(cx, "background_task.stopped_toast"),
                                None,
                                cx,
                            );
                        });
                    }
                    Ok(SubagentStopOutcome::Unsupported) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Warning,
                                tr!(cx, "background_task.stop_unsupported_toast"),
                                None,
                                cx,
                            );
                        });
                    }
                    Ok(SubagentStopOutcome::NotRunning) => {}
                    Err(err) => {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.push_toast(
                                ToastTone::Error,
                                tr!(cx, "background_task.cancel"),
                                Some(err.into()),
                                cx,
                            );
                        });
                    }
                }
            });
        });
    }

    fn toggle_running_panel(&mut self, cx: &mut Context<Self>) {
        let key = SharedString::new_static("running-items-panel");

        self.running_panel_disclosure.toggle(
            key,
            |this: &mut Self| &mut this.running_panel_disclosure,
            |_this, _key, _cx| {},
            cx,
        );

        cx.notify();
    }

    fn render_running_items_tray(
        &self,
        chat_id: &ChatId,
        active_subagents: &[SubagentSummary],
        active_tasks: &[BackgroundTask],
        attention_subagents: &HashSet<SubagentId>,
        main_idle: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let total = active_subagents.len() + active_tasks.len();

        if total == 0 {
            return div().into_any_element();
        }

        let max_width = match self.last_slice.chat_width {
            ChatWidthPreference::Comfortable => Some(px(CHAT_WIDTH_COMFORTABLE_PX as f32)),
            ChatWidthPreference::Wide => Some(px(CHAT_WIDTH_WIDE_PX as f32)),
            ChatWidthPreference::Full => None,
        };

        let summary_label = if !active_subagents.is_empty() && !active_tasks.is_empty() {
            tr!(
                cx,
                "background_task.mixed_running",
                subagents = active_subagents.len(),
                tasks = active_tasks.len()
            )
        } else if !active_subagents.is_empty() {
            if active_subagents.len() == 1 {
                tr!(cx, "subagent.active_bar_single")
            } else {
                tr!(
                    cx,
                    "subagent.active_bar_multiple",
                    count = active_subagents.len()
                )
            }
        } else if active_tasks.len() == 1 {
            tr!(cx, "background_task.running_single")
        } else {
            tr!(
                cx,
                "background_task.running_multiple",
                count = active_tasks.len()
            )
        };

        let leading_icon: AnyElement = if active_subagents.is_empty() && !active_tasks.is_empty() {
            TerminalCaretIndicator::new("running-tray-caret")
                .size(px(14.0))
                .color(theme.accent)
                .into_any_element()
        } else {
            DotPulseSpinner::new("running-tray-dots")
                .size(px(13.5))
                .color(theme.accent)
                .into_any_element()
        };

        let latest_detail = if let Some(latest) = active_subagents.last() {
            let mut text = if latest.label.trim().is_empty() {
                tr!(cx, "subagent.default_label").to_string()
            } else {
                latest.label.clone()
            };

            if let Some(op) = &latest.current_operation {
                let op_text = op
                    .summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(op.tool_name.as_str());

                if !op_text.is_empty() {
                    text.push_str(": ");
                    text.push_str(op_text);
                }
            }

            text
        } else if let Some(task) = active_tasks.last() {
            task.command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(task.label.as_str())
                .to_string()
        } else {
            String::new()
        };

        let panel_key = SharedString::new_static("running-items-panel");
        let is_open = self.running_panel_disclosure.is_open(&panel_key);
        let is_mounted = self.running_panel_disclosure.is_mounted(&panel_key);
        let initial_open = self.running_panel_disclosure.initial_open(&panel_key);
        let now = now_ms();

        // Right-side quick actions (preserving legacy debug selectors for existing subagent bar tests).
        let mut actions = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if active_subagents.len() == 1
            && active_tasks.is_empty()
            && let Some(latest) = active_subagents.first()
            && latest.can_stop
        {
            let stop_chat = chat_id.clone();
            let stop_id = latest.subagent_id.clone();

            actions = actions.child(
                div()
                    .debug_selector(|| "active-subagents-bar-stop".to_string())
                    .child(
                        Button::new("active-subagents-stop", tr!(cx, "subagent.stop"))
                            .size(UiSize::Xs)
                            .danger()
                            .icon(IconName::Square)
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                cx.stop_propagation();
                                this.stop_subagent_for_chat(stop_chat.clone(), stop_id.clone(), cx);
                            })),
                    ),
            );
        }

        if let Some(latest) = active_subagents.last() {
            let view_chat = chat_id.clone();
            let view_id = latest.subagent_id.clone();

            actions = actions.child(
                div()
                    .debug_selector(|| "active-subagents-bar-view".to_string())
                    .child(
                        Button::new("active-subagents-view", tr!(cx, "subagent.show"))
                            .size(UiSize::Xs)
                            .ghost()
                            .icon(IconName::PanelBottom)
                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                cx.stop_propagation();
                                this.open_subagent_sheet(view_chat.clone(), view_id.clone(), cx);
                            })),
                    ),
            );
        } else if let Some(task) = active_tasks.last() {
            let view_chat = chat_id.clone();
            let view_task = task.task_id.clone();

            actions = actions.child(
                Button::new(
                    "active-bg-task-view",
                    tr!(cx, "background_task.view_output"),
                )
                .size(UiSize::Xs)
                .ghost()
                .icon(IconName::Terminal)
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    cx.stop_propagation();
                    this.open_background_task_sheet(view_chat.clone(), view_task.clone(), cx);
                })),
            );
        }

        // Bottom Idle Shimmer Popover (`w-80` grouped popover trigger when multiple items or idle).
        if main_idle && total > 1 {
            let pop_chat = chat_id.clone();
            let pop_subs = active_subagents.to_vec();
            let pop_tasks = active_tasks.to_vec();
            let pop_attention = attention_subagents.clone();
            let this_entity = cx.entity().clone();

            actions = actions.child(
                PopoverMenu::new("running-items-popover")
                    .attach(Anchor::BottomRight)
                    .anchor(Anchor::TopRight)
                    .offset(point(px(0.0), px(-6.0)))
                    .priority(OVERLAY_PRIORITY_POPOVER)
                    .trigger_with_open(move |open, _window, cx| {
                        let theme = cx.theme();
                        let hover_bg = theme.bg_control_hover;

                        div()
                            .id("running-items-popover-trigger")
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded_full()
                            .bg(if open {
                                theme.bg_control_hover
                            } else {
                                theme.bg_control
                            })
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_secondary)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .child(tr!(
                                cx,
                                "background_task.running_items_title",
                                count = total
                            ))
                            .child(
                                Icon::new(IconName::ChevronUp)
                                    .size(px(11.5))
                                    .color(theme.fg_muted),
                            )
                    })
                    .content_with_debug_selector(
                        "running-items-popover-card",
                        move |_window, cx| {
                            render_running_items_popover_content(
                                &this_entity,
                                &pop_chat,
                                &pop_subs,
                                &pop_tasks,
                                &pop_attention,
                                now,
                                cx,
                            )
                        },
                    ),
            );
        }

        actions = actions.child(render_rotating_chevron(
            "running-panel-chevron",
            is_open,
            px(12.5),
            theme.fg_muted,
        ));

        let title_node: AnyElement = if main_idle {
            ShimmerText::new("running-tray-shimmer", summary_label)
                .active(true)
                .font_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .colors(theme.fg_secondary, theme.fg_primary)
                .into_any_element()
        } else {
            div()
                .flex_shrink_0()
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.fg_primary)
                .child(summary_label)
                .into_any_element()
        };

        let hover_bg = theme.bg_control;

        let header = div()
            .id("running-items-header")
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .w_full()
            .px(px(12.0))
            .py(px(6.5))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.toggle_running_panel(cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .min_w_0()
                    .flex_1()
                    .child(leading_icon)
                    .child(title_node)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .text_color(theme.fg_muted)
                            .child(latest_detail),
                    ),
            )
            .child(actions);

        let mut bar = div()
            .debug_selector(|| "active-subagents-bar".to_string())
            .relative()
            .flex()
            .flex_col()
            .w_full()
            .rounded(px(12.0))
            .border_1()
            .border_color(if !attention_subagents.is_empty() {
                theme.warn.opacity(0.45)
            } else {
                theme.accent_border
            })
            .bg(theme.bg_panel)
            .shadow(theme.shadow_card.clone())
            .overflow_hidden()
            .child(SurfaceRim::inset_hairline(px(12.0), theme.surface_hairline))
            .child(header);

        if is_mounted {
            let entity = cx.entity().clone();

            let list_body = render_running_items_expanded_list(
                &entity,
                chat_id,
                active_subagents,
                active_tasks,
                attention_subagents,
                now,
                cx,
            );

            bar = bar.child(
                CollapsibleReveal::new("running-items-reveal", is_open, list_body)
                    .initial_open(initial_open),
            );
        }

        if let Some(width) = max_width {
            bar = bar.max_w(width);
        }

        div()
            .flex()
            .justify_center()
            .w_full()
            .px(px(24.0))
            .pt(px(4.0))
            .child(bar)
            .into_any_element()
    }
}

fn derive_chat_activity(
    slots: &ViewSlots,
    latest_preview: Option<String>,
    changed_files: usize,
) -> ChatActivitySummary {
    let active_subagent_count = slots
        .subagents
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|s| s.status.is_active())
        .count();

    let active_background_task_count = slots
        .background_tasks
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|t| {
            matches!(
                t.status,
                BackgroundTaskStatus::Pending
                    | BackgroundTaskStatus::Running
                    | BackgroundTaskStatus::Stopping
            )
        })
        .count();

    let plan_total = slots.plan.len();

    let plan_completed = slots
        .plan
        .iter()
        .filter(|step| step.status == PlanStepStatus::Completed)
        .count();

    let active_plan_step = slots
        .plan
        .iter()
        .find(|step| step.status == PlanStepStatus::InProgress)
        .map(|step| step.content.clone());

    let (
        plan_artifact_title,
        plan_artifact_summary,
        plan_artifact_path,
        plan_artifact_awaiting_review,
    ) = match &slots.latest_plan_artifact {
        Some(art) => (
            Some(art.title.clone()),
            art.summary.clone(),
            art.path.clone(),
            art.request_feedback && art.status == ArtifactStatus::AwaitingReview,
        ),
        None => (None, None, None, false),
    };

    let (
        pending_blocker_title,
        pending_blocker_detail,
        pending_permission_request_id,
        pending_approve_option_id,
        pending_deny_option_id,
    ) = if let Some(perm) = slots.pending_permissions.first() {
        let approve_opt = perm
            .options
            .iter()
            .find(|o| {
                o.kind == PermissionOptionKind::AllowOnce
                    && !is_client_mcp_approval_option_id(&o.option_id)
            })
            .or_else(|| {
                perm.options.iter().find(|o| {
                    o.kind == PermissionOptionKind::AllowAlways
                        && !is_client_mcp_approval_option_id(&o.option_id)
                })
            })
            .map(|o| o.option_id.clone());

        let deny_opt = perm
            .options
            .iter()
            .find(|o| {
                matches!(
                    o.kind,
                    PermissionOptionKind::RejectOnce | PermissionOptionKind::RejectAlways
                )
            })
            .map(|o| o.option_id.clone());

        (
            Some(perm.title.clone()),
            perm.raw_input_preview.clone(),
            Some(perm.permission_request_id.clone()),
            approve_opt,
            deny_opt,
        )
    } else if let Some(question) = slots
        .pending_questions
        .as_deref()
        .and_then(|list| list.first())
    {
        let title = question
            .message
            .clone()
            .or_else(|| question.questions.first().map(|q| q.prompt.clone()))
            .unwrap_or_else(|| "Question pending".to_string());

        (Some(title), None, None, None, None)
    } else if let Some(url) = slots
        .pending_url_elicitations
        .as_deref()
        .and_then(|list| list.first())
    {
        (
            Some(url.message.clone()),
            Some(url.display_host.clone()),
            None,
            None,
            None,
        )
    } else {
        (None, None, None, None, None)
    };

    ChatActivitySummary {
        active_subagent_count,
        active_background_task_count,
        has_unread: false,
        latest_preview,
        plan_completed,
        plan_total,
        active_plan_step,
        plan_artifact_title,
        plan_artifact_summary,
        plan_artifact_path,
        plan_artifact_awaiting_review,
        pending_blocker_title,
        pending_blocker_detail,
        pending_permission_request_id,
        pending_approve_option_id,
        pending_deny_option_id,
        changed_files,
    }
}

fn first_pending_subagent_label(slots: &ViewSlots) -> Option<&str> {
    slots
        .pending_permissions
        .first()
        .and_then(|p| p.subagent_label.as_deref())
        .or_else(|| {
            slots
                .pending_questions
                .as_deref()
                .and_then(|list| list.first())
                .and_then(|q| q.subagent_label.as_deref())
        })
        .or_else(|| {
            slots
                .pending_url_elicitations
                .as_deref()
                .and_then(|list| list.first())
                .and_then(|u| u.subagent_label.as_deref())
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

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

        let mut root = div()
            .size_full()
            .pr(px(INSET_MARGIN))
            .pb(px(INSET_MARGIN))
            .bg(cx.theme().bg_frame)
            .child(InsetCanvas::new().child(canvas_body));

        if let Some((pending, open)) = self.pending_trust.current() {
            let entity_select = cx.entity().clone();
            let entity_copy = cx.entity().clone();
            let entity_approve = cx.entity().clone();
            let entity_without = cx.entity().clone();
            let entity_cancel = cx.entity().clone();

            root = root.child(render_workspace_trust_modal(
                WorkspaceTrustModalData {
                    workspace_name: pending.workspace.name.as_str(),
                    provider_name: pending.provider.name.as_str(),
                    bundle_hash: pending.bundle_hash.as_str(),
                    previously_approved: pending.previously_approved,
                    files: &pending.files,
                },
                self.trust_selected_file_index,
                open,
                TrustModalHandlers {
                    on_select_file: Rc::new(move |idx, _window, cx| {
                        entity_select.update(cx, |this, cx| {
                            this.trust_selected_file_index = idx;

                            cx.notify();
                        });
                    }),
                    on_copy_file: Rc::new(move |content, _window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(content));

                        entity_copy.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Success,
                                    tr!(cx, "prompt.trust_copied_toast"),
                                    None,
                                    cx,
                                );
                            });
                        });
                    }),
                    on_approve: Rc::new(move |mode, _window, cx| {
                        entity_approve.update(cx, |this, cx| {
                            this.resolve_workspace_trust(Some(mode), true, cx);
                        });
                    }),
                    on_continue_without: Rc::new(move |_window, cx| {
                        entity_without.update(cx, |this, cx| {
                            this.resolve_workspace_trust(None, true, cx);
                        });
                    }),
                    on_cancel: Rc::new(move |_window, cx| {
                        entity_cancel.update(cx, |this, cx| {
                            this.resolve_workspace_trust(None, false, cx);
                        });
                    }),
                },
                cx,
            ));
        }

        root
    }
}

fn render_running_items_expanded_list(
    workspace_entity: &Entity<WorkspaceView>,
    chat_id: &ChatId,
    active_subagents: &[SubagentSummary],
    active_tasks: &[BackgroundTask],
    attention_subagents: &HashSet<SubagentId>,
    now_ms: u64,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let surface = theme.bg_panel;
    let hover_bg = theme.bg_control;

    let mut list = div()
        .id("running-items-tray-list")
        .flex()
        .flex_col()
        .w_full()
        .max_h(px(200.0))
        .overflow_y_scroll()
        .border_t_1()
        .border_color(theme.border_subtle);

    for sub in active_subagents {
        let needs_attention = attention_subagents.contains(&sub.subagent_id);
        let row_group = SharedString::from(format!("running-row-sa-{}", sub.subagent_id.as_str()));

        let label = if sub.label.trim().is_empty() {
            tr!(cx, "subagent.default_label")
        } else {
            SharedString::from(sub.label.clone())
        };

        let elapsed = format_subagent_elapsed(sub, now_ms);

        let entity_open = workspace_entity.clone();
        let open_chat = chat_id.clone();
        let open_id = sub.subagent_id.clone();

        let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if let Some(el) = elapsed {
            right = right.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(el),
            );
        }

        if sub.can_stop {
            let entity_stop = workspace_entity.clone();
            let stop_chat = chat_id.clone();
            let stop_id = sub.subagent_id.clone();
            let danger = theme.danger;
            let danger_soft = theme.danger_soft;

            right = right.child(
                div()
                    .id(SharedString::from(format!("{row_group}-stop")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .opacity(0.0)
                    .group_hover(row_group.clone(), |s| s.opacity(1.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(danger_soft))
                    .tooltip(tooltip_text(tr!(cx, "subagent.stop")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();

                        entity_stop.update(cx, |this, cx| {
                            this.stop_subagent_for_chat(stop_chat.clone(), stop_id.clone(), cx);
                        });
                    })
                    .child(Icon::new(IconName::Square).size(px(11.0)).color(danger)),
            );
        }

        let row = div()
            .id(SharedString::from(format!("{row_group}-btn")))
            .group(row_group.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .px(px(12.0))
            .py(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(move |_ev: &ClickEvent, _window, cx| {
                entity_open.update(cx, |this, cx| {
                    this.open_subagent_sheet(open_chat.clone(), open_id.clone(), cx);
                });
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(subagent_status_icon_for(
                        SharedString::from(format!("{row_group}-icon")),
                        sub.status,
                        needs_attention,
                        false,
                        px(12.5),
                        theme,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(12.0))
                            .text_color(theme.fg_primary)
                            .child(label),
                    )
                    .child(
                        div()
                            .opacity(0.0)
                            .group_hover(row_group, |s| s.opacity(1.0))
                            .child(EdgeFadeMask::right(surface, px(20.0))),
                    ),
            )
            .child(right);

        list = list.child(row);
    }

    for task in active_tasks {
        let row_group = SharedString::from(format!("running-row-bg-{}", task.task_id.as_str()));

        let label = task
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(task.label.as_str())
            .to_string();

        let elapsed = format_background_task_elapsed(
            task.started_at_ms,
            task.settled_at_ms,
            task.duration_ms,
            task.status,
            now_ms,
        );

        let entity_open = workspace_entity.clone();
        let open_chat = chat_id.clone();
        let open_task = task.task_id.clone();

        let mut right = div().flex().items_center().gap(px(6.0)).flex_shrink_0();

        if let Some(el) = elapsed {
            right = right.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(el),
            );
        }

        if task.can_stop == Some(true) {
            let entity_stop = workspace_entity.clone();
            let stop_chat = chat_id.clone();
            let stop_task = task.task_id.clone();
            let danger = theme.danger;
            let danger_soft = theme.danger_soft;

            right = right.child(
                div()
                    .id(SharedString::from(format!("{row_group}-stop")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .opacity(0.0)
                    .group_hover(row_group.clone(), |s| s.opacity(1.0))
                    .cursor_pointer()
                    .hover(move |s| s.bg(danger_soft))
                    .tooltip(tooltip_text(tr!(cx, "background_task.cancel")))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();

                        entity_stop.update(cx, |this, cx| {
                            this.stop_background_task_for_chat(
                                stop_chat.clone(),
                                stop_task.clone(),
                                cx,
                            );
                        });
                    })
                    .child(Icon::new(IconName::Square).size(px(11.0)).color(danger)),
            );
        }

        let row = div()
            .id(SharedString::from(format!("{row_group}-btn")))
            .group(row_group.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .px(px(12.0))
            .py(px(6.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(move |_ev: &ClickEvent, _window, cx| {
                entity_open.update(cx, |this, cx| {
                    this.open_background_task_sheet(open_chat.clone(), open_task.clone(), cx);
                });
            })
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(background_task_status_icon(
                        SharedString::from(format!("{row_group}-icon")),
                        task.status,
                        px(13.0),
                        theme,
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(theme.mono_font_family.clone())
                            .text_size(px(11.5))
                            .text_color(theme.fg_primary)
                            .child(label),
                    )
                    .child(
                        div()
                            .opacity(0.0)
                            .group_hover(row_group, |s| s.opacity(1.0))
                            .child(EdgeFadeMask::right(surface, px(20.0))),
                    ),
            )
            .child(right);

        list = list.child(row);
    }

    list.into_any_element()
}

fn render_running_items_popover_content(
    workspace_entity: &Entity<WorkspaceView>,
    chat_id: &ChatId,
    active_subagents: &[SubagentSummary],
    active_tasks: &[BackgroundTask],
    attention_subagents: &HashSet<SubagentId>,
    now_ms: u64,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let hover_bg = theme.bg_control_hover;

    let mut card = div()
        .id("running-items-popover-card")
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w(px(320.0))
        .max_h(px(360.0))
        .overflow_y_scroll()
        .p(px(8.0));

    if !active_subagents.is_empty() {
        card = card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(6.0))
                .py(px(2.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "background_task.subagents_section")),
                )
                .child(Badge::new(active_subagents.len().to_string()).tone(UiTone::Accent)),
        );

        for sub in active_subagents {
            let needs_attention = attention_subagents.contains(&sub.subagent_id);

            let label = if sub.label.trim().is_empty() {
                tr!(cx, "subagent.default_label")
            } else {
                SharedString::from(sub.label.clone())
            };

            let elapsed = format_subagent_elapsed(sub, now_ms);
            let entity_open = workspace_entity.clone();
            let open_chat = chat_id.clone();
            let open_id = sub.subagent_id.clone();

            let mut row = div()
                .id(SharedString::from(format!(
                    "pop-subagent-{}",
                    sub.subagent_id.as_str()
                )))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_ev: &ClickEvent, _window, cx| {
                    entity_open.update(cx, |this, cx| {
                        this.open_subagent_sheet(open_chat.clone(), open_id.clone(), cx);
                    });
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .min_w_0()
                        .flex_1()
                        .child(subagent_status_icon_for(
                            SharedString::from(format!("pop-sa-icon-{}", sub.subagent_id.as_str())),
                            sub.status,
                            needs_attention,
                            false,
                            px(12.5),
                            theme,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.0))
                                .text_color(theme.fg_primary)
                                .child(label),
                        ),
                );

            if let Some(el) = elapsed {
                row = row.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(el),
                );
            }

            card = card.child(row);
        }
    }

    if !active_tasks.is_empty() {
        if !active_subagents.is_empty() {
            card = card.child(div().w_full().h(px(1.0)).bg(theme.border_subtle));
        }

        card = card.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(6.0))
                .py(px(2.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "background_task.section_title")),
                )
                .child(Badge::new(active_tasks.len().to_string()).tone(UiTone::Accent)),
        );

        for task in active_tasks {
            let label = task
                .command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(task.label.as_str())
                .to_string();

            let elapsed = format_background_task_elapsed(
                task.started_at_ms,
                task.settled_at_ms,
                task.duration_ms,
                task.status,
                now_ms,
            );

            let entity_open = workspace_entity.clone();
            let open_chat = chat_id.clone();
            let open_task = task.task_id.clone();

            let mut row = div()
                .id(SharedString::from(format!(
                    "pop-bgtask-{}",
                    task.task_id.as_str()
                )))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_ev: &ClickEvent, _window, cx| {
                    entity_open.update(cx, |this, cx| {
                        this.open_background_task_sheet(open_chat.clone(), open_task.clone(), cx);
                    });
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(7.0))
                        .min_w_0()
                        .flex_1()
                        .child(background_task_status_icon(
                            SharedString::from(format!("pop-bg-icon-{}", task.task_id.as_str())),
                            task.status,
                            px(13.0),
                            theme,
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(px(11.5))
                                .text_color(theme.fg_primary)
                                .child(label),
                        ),
                );

            if let Some(el) = elapsed {
                row = row.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.fg_muted)
                        .child(el),
                );
            }

            card = card.child(row);
        }
    }

    card.into_any_element()
}

fn format_byte_delta(delta: i64) -> String {
    let sign = if delta >= 0 { "+" } else { "-" };

    let abs = delta.unsigned_abs();

    if abs >= 1024 * 1024 {
        format!("{sign}{:.1} MB", abs as f64 / (1024.0 * 1024.0))
    } else if abs >= 1024 {
        format!("{sign}{:.1} KB", abs as f64 / 1024.0)
    } else {
        format!("{sign}{abs} B")
    }
}
