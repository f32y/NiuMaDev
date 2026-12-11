//! Root window view composed of flat parallel `PaneSlot` islands, a resizable sidebar split,
//! and a centralized root `OverlayHost`.

mod background_task_sheet;
mod cache_expiry;
mod client_commands;
mod clipboard_media;
mod completion_popup;
mod composer_view;
mod content_view;
mod feed_view;
mod onboarding_dialog;
mod project_history_dialog;
mod prompt_cards;
mod quick_search_dialog;
mod resume_session_dialog;
mod settings_about;
mod settings_appearance;
mod settings_dialog;
mod settings_mcp;
mod settings_providers;
mod settings_remote;
mod settings_sessions;
mod settings_shortcuts;
mod settings_terminal;
mod settings_terminal_appearance;
mod settings_workspaces;
mod sidebar_view;
mod status_bar;
mod subagent_sheet;
mod terminal_panes;
mod topbar_view;
mod update_card;
mod workspace_view;

#[cfg(test)]
mod terminal_tests;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::env;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnimationExt, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, OperatingSystem, ParentElement,
    PathPromptOptions, Pixels, Render, SharedString, SpringAnimation, SpringConfig, SpringPlayback,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, px,
};
#[cfg(not(test))]
use gpui_tokio::Tokio;
use nmd_chat_ui::{
    ImageLightboxEvent, ImageLightboxRequest, ImageLightboxView, LightboxPayload,
    MermaidLightboxRequest,
};
use nmd_protocol::chat::{BlobRef, FileReference, RewindCapabilities, RewindScope};
use nmd_protocol::id::{ChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_protocol::provider::ProviderConfig;
use nmd_runtime::active_chat::RewindRuntimeOutcome;
#[cfg(not(test))]
use nmd_terminal::detect_terminal_profiles;
use nmd_ui::{
    ActiveTheme, AnimatedPresence, Button, ConfirmDialog, ConfirmTone, Icon, IconName, ModalDialog,
    OVERLAY_PRIORITY_CONFIRM, OverlayHost, OverlayLayer, OverlayMotion, PaneSlot, ResizableSplit,
    TextInputEvent, TextInputView, ToastQueue, ToastTone, ToastViewport, UiSize, tr,
};
#[cfg(not(test))]
use tracing::warn;

use self::cache_expiry::{format_cache_minutes_label, format_elapsed_cache_duration};
use self::content_view::ContentView;
use self::feed_view::FeedView;
use self::onboarding_dialog::{OnboardingDialog, OnboardingMode};
use self::project_history_dialog::ProjectHistoryDialog;
use self::quick_search_dialog::QuickSearchDialog;
use self::resume_session_dialog::ResumeSessionDialog;
use self::settings_dialog::SettingsDialog;
use self::sidebar_view::SidebarView;
use self::topbar_view::TopbarView;
use self::update_card::render_update_notification_card;
use self::workspace_view::WorkspaceView;
use crate::app_store::{
    ActiveSurface, AppStore, SIDEBAR_DEFAULT_WIDTH, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH,
    ShellLayoutSlice, TerminalSummary, display_chat_title, is_chat_busy,
};
#[cfg(not(test))]
use crate::cli::CliAction;
#[cfg(not(test))]
use crate::ipc::subscribe_cli_actions;
#[cfg(not(test))]
use crate::notifications::subscribe_notification_activations;
use crate::runtime_bridge::RuntimeBridge;
use crate::shortcuts::{
    AddWorkspace, CloseTab, CloseWindow, ImportSessions, NavigateBack, NavigateForward, NewChat,
    NewTerminal, NextTab, OpenSettings, PrevTab, QuickSearch, Quit, SelectTab1, SelectTab2,
    SelectTab3, SelectTab4, SelectTab5, SelectTab6, SelectTab7, SelectTab8, SelectTab9,
    ToggleAppearance, ToggleSidebar, ToggleTerminalDrawer,
};
use crate::update::{UpdaterController, UpdaterRuntimeConfig};
use crate::window::{TITLEBAR_HEIGHT, capture_window_bounds};

pub(crate) const INSET_MARGIN: f32 = 8.0;
pub(crate) const SIDEBAR_SPRING: SpringConfig = SpringConfig::new(900.0, 60.0, 1.0);

#[derive(Clone, Debug)]
enum ConfirmTarget {
    DeleteChat {
        chat_id: ChatId,
        title: String,
    },
    DeleteWorkspace {
        workspace_id: WorkspaceId,
        name: String,
    },
    HibernateChat {
        chat_id: ChatId,
        title: String,
    },
    ArchiveChat {
        chat_id: ChatId,
        title: String,
    },
    CloseChat {
        chat_id: ChatId,
        title: String,
        is_busy: bool,
    },
    CloseTerminal {
        terminal_id: TerminalId,
        title: String,
        is_busy: bool,
    },
    HibernateTerminal {
        terminal_id: TerminalId,
        title: String,
    },
    HibernateWorkspaceChats {
        workspace_id: WorkspaceId,
        name: String,
        busy_count: usize,
    },
    CloseWorkspaceTabs {
        workspace_id: WorkspaceId,
        name: String,
        tab_count: usize,
        busy_count: usize,
    },
    CloseWindow {
        busy_count: usize,
        quit_app: bool,
    },
    ForkTurn {
        chat_id: ChatId,
        turn: u32,
        preview: Option<SharedString>,
        is_latest_turn: bool,
    },
    RewindTurn {
        chat_id: ChatId,
        turn: u32,
        preview: Option<SharedString>,
        capabilities: RewindCapabilities,
    },
    CacheExpiredSend {
        chat_id: ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        elapsed_ms: u64,
        ttl_minutes: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TerminalControlCommand {
    Clear(TerminalId),
    Restart(TerminalId),
}

/// Root-level modal, confirmation, and toast coordinator shared by shell panes.
pub(crate) struct ShellOverlayState {
    add_workspace: AnimatedPresence<()>,
    quick_search: AnimatedPresence<()>,
    resume_session: AnimatedPresence<WorkspaceId>,
    project_history: AnimatedPresence<WorkspaceId>,
    settings: AnimatedPresence<()>,
    onboarding: AnimatedPresence<OnboardingMode>,
    settings_provider_request: Option<(u64, ProviderId)>,
    settings_workspace_request: Option<(u64, WorkspaceId)>,
    settings_sessions_request: Option<(u64, Option<WorkspaceId>)>,
    settings_terminal_request: Option<u64>,
    terminal_command_request: Option<(u64, TerminalControlCommand)>,
    settings_request_seq: u64,
    image_lightbox: AnimatedPresence<LightboxPayload>,
    confirm_delete: AnimatedPresence<ConfirmTarget>,
    confirm_dont_ask_again: bool,
    rewind_scope: RewindScope,
    pub toasts: Entity<ToastQueue>,
}

impl ShellOverlayState {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let toasts = cx.new(|_| ToastQueue::new());

        Self {
            add_workspace: AnimatedPresence::closed(),
            quick_search: AnimatedPresence::closed(),
            resume_session: AnimatedPresence::closed(),
            project_history: AnimatedPresence::closed(),
            settings: AnimatedPresence::closed(),
            onboarding: AnimatedPresence::closed(),
            settings_provider_request: None,
            settings_workspace_request: None,
            settings_sessions_request: None,
            settings_terminal_request: None,
            terminal_command_request: None,
            settings_request_seq: 0,
            image_lightbox: AnimatedPresence::closed(),
            confirm_delete: AnimatedPresence::closed(),
            confirm_dont_ask_again: false,
            rewind_scope: RewindScope::ConversationOnly,
            toasts,
        }
    }

    pub fn is_add_workspace_open(&self) -> bool {
        self.add_workspace.is_open()
    }

    pub fn is_quick_search_open(&self) -> bool {
        self.quick_search.is_open()
    }

    pub fn is_resume_session_open(&self) -> bool {
        self.resume_session.is_open()
    }

    pub fn resume_session_workspace_id(&self) -> Option<&WorkspaceId> {
        self.resume_session.current().map(|(ws_id, _)| ws_id)
    }

    pub fn is_project_history_open(&self) -> bool {
        self.project_history.is_open()
    }

    pub fn project_history_workspace_id(&self) -> Option<&WorkspaceId> {
        self.project_history.current().map(|(ws_id, _)| ws_id)
    }

    pub fn is_settings_open(&self) -> bool {
        self.settings.is_open()
    }

    pub fn is_onboarding_open(&self) -> bool {
        self.onboarding.is_open()
    }

    pub fn onboarding_mode(&self) -> Option<OnboardingMode> {
        self.onboarding.current().map(|(mode, _)| *mode)
    }

    fn is_first_launch_onboarding_open(&self) -> bool {
        self.onboarding.is_open() && self.onboarding_mode() == Some(OnboardingMode::FirstLaunch)
    }

    pub fn is_confirm_open(&self) -> bool {
        self.confirm_delete.is_open()
    }

    pub fn confirm_dont_ask_again(&self) -> bool {
        self.confirm_dont_ask_again
    }

    pub fn set_confirm_dont_ask_again(&mut self, checked: bool, cx: &mut Context<Self>) {
        if self.confirm_dont_ask_again != checked {
            self.confirm_dont_ask_again = checked;

            cx.notify();
        }
    }

    pub fn settings_provider_request(&self) -> Option<(u64, &ProviderId)> {
        self.settings_provider_request
            .as_ref()
            .map(|(seq, id)| (*seq, id))
    }

    pub fn settings_workspace_request(&self) -> Option<(u64, &WorkspaceId)> {
        self.settings_workspace_request
            .as_ref()
            .map(|(seq, id)| (*seq, id))
    }

    pub fn settings_sessions_request(&self) -> Option<(u64, Option<&WorkspaceId>)> {
        self.settings_sessions_request
            .as_ref()
            .map(|(seq, id)| (*seq, id.as_ref()))
    }

    pub fn settings_terminal_request(&self) -> Option<u64> {
        self.settings_terminal_request
    }

    pub fn terminal_command_request(&self) -> Option<(u64, &TerminalControlCommand)> {
        self.terminal_command_request
            .as_ref()
            .map(|(seq, cmd)| (*seq, cmd))
    }

    pub fn open_terminal_settings(&mut self, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);

        self.settings_request_seq = self.settings_request_seq.wrapping_add(1);
        self.settings_terminal_request = Some(self.settings_request_seq);

        self.settings.open((), cx);
    }

    pub fn request_terminal_clear(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        self.settings_request_seq = self.settings_request_seq.wrapping_add(1);

        self.terminal_command_request = Some((
            self.settings_request_seq,
            TerminalControlCommand::Clear(terminal_id),
        ));

        cx.notify();
    }

    pub fn request_terminal_restart(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        self.settings_request_seq = self.settings_request_seq.wrapping_add(1);

        self.terminal_command_request = Some((
            self.settings_request_seq,
            TerminalControlCommand::Restart(terminal_id),
        ));

        cx.notify();
    }

    pub fn is_image_lightbox_open(&self) -> bool {
        self.image_lightbox.is_open()
    }

    pub fn has_blocking_modal(&self) -> bool {
        self.add_workspace.is_open()
            || self.quick_search.is_open()
            || self.resume_session.is_open()
            || self.project_history.is_open()
            || self.settings.is_open()
            || self.onboarding.is_open()
            || self.image_lightbox.is_open()
            || self.confirm_delete.is_open()
    }

    pub fn is_image_lightbox_mounted(&self) -> bool {
        self.image_lightbox.is_mounted()
    }

    pub fn image_lightbox_payload(&self) -> Option<&LightboxPayload> {
        self.image_lightbox.current().map(|(req, _)| req)
    }

    #[cfg(test)]
    pub fn is_quick_search_mounted(&self) -> bool {
        self.quick_search.is_mounted()
    }

    #[cfg(test)]
    pub fn is_settings_mounted(&self) -> bool {
        self.settings.is_mounted()
    }

    pub fn open_add_workspace(&mut self, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
        self.add_workspace.open((), cx);
    }

    pub fn open_quick_search(&mut self, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
        self.quick_search.open((), cx);
    }

    pub fn open_resume_session(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
        self.resume_session.open(workspace_id, cx);
    }

    pub fn open_project_history(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
        self.project_history.open(workspace_id, cx);
    }

    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
        self.settings.open((), cx);
    }

    pub fn open_onboarding(&mut self, mode: OnboardingMode, cx: &mut Context<Self>) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
        self.onboarding.open(mode, cx);
    }

    pub fn dismiss_onboarding(&mut self, cx: &mut Context<Self>) {
        self.onboarding.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.onboarding,
            cx,
        );
    }

    pub fn open_provider_settings(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);

        self.settings_request_seq = self.settings_request_seq.saturating_add(1);
        self.settings_provider_request = Some((self.settings_request_seq, provider_id));

        self.settings.open((), cx);
    }

    pub fn open_workspace_settings(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);

        self.settings_request_seq = self.settings_request_seq.saturating_add(1);
        self.settings_workspace_request = Some((self.settings_request_seq, workspace_id));

        self.settings.open((), cx);
    }

    pub fn open_external_sessions_settings(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        cx: &mut Context<Self>,
    ) {
        if self.is_first_launch_onboarding_open() {
            return;
        }

        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.onboarding.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);

        self.settings_request_seq = self.settings_request_seq.saturating_add(1);
        self.settings_sessions_request = Some((self.settings_request_seq, workspace_id));

        self.settings.open((), cx);
    }

    pub fn open_image_lightbox(&mut self, request: ImageLightboxRequest, cx: &mut Context<Self>) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);

        self.image_lightbox
            .open(LightboxPayload::Images(request), cx);
    }

    pub fn open_mermaid_lightbox(
        &mut self,
        request: MermaidLightboxRequest,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);

        self.image_lightbox
            .open(LightboxPayload::Mermaid(request), cx);
    }

    pub fn close_non_onboarding_modals(&mut self, cx: &mut Context<Self>) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.resume_session.close_immediately(cx);
        self.project_history.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);
        self.confirm_delete.close_immediately(cx);
    }

    pub fn dismiss_image_lightbox(&mut self, cx: &mut Context<Self>) {
        self.image_lightbox.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.image_lightbox,
            cx,
        );
    }

    pub fn confirm_delete_chat(&mut self, chat_id: ChatId, title: String, cx: &mut Context<Self>) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete
            .open(ConfirmTarget::DeleteChat { chat_id, title }, cx);
    }

    pub fn confirm_delete_workspace(
        &mut self,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete
            .open(ConfirmTarget::DeleteWorkspace { workspace_id, name }, cx);
    }

    pub fn confirm_hibernate_chat(
        &mut self,
        chat_id: ChatId,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete
            .open(ConfirmTarget::HibernateChat { chat_id, title }, cx);
    }

    pub fn confirm_archive_chat(&mut self, chat_id: ChatId, title: String, cx: &mut Context<Self>) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete
            .open(ConfirmTarget::ArchiveChat { chat_id, title }, cx);
    }

    pub fn confirm_close_chat(
        &mut self,
        chat_id: ChatId,
        title: String,
        is_busy: bool,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete.open(
            ConfirmTarget::CloseChat {
                chat_id,
                title,
                is_busy,
            },
            cx,
        );
    }

    pub fn confirm_close_terminal(
        &mut self,
        terminal_id: TerminalId,
        title: String,
        is_busy: bool,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete.open(
            ConfirmTarget::CloseTerminal {
                terminal_id,
                title,
                is_busy,
            },
            cx,
        );
    }

    pub fn confirm_hibernate_terminal(
        &mut self,
        terminal_id: TerminalId,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete
            .open(ConfirmTarget::HibernateTerminal { terminal_id, title }, cx);
    }

    pub fn confirm_hibernate_workspace_chats(
        &mut self,
        workspace_id: WorkspaceId,
        name: String,
        busy_count: usize,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete.open(
            ConfirmTarget::HibernateWorkspaceChats {
                workspace_id,
                name,
                busy_count,
            },
            cx,
        );
    }

    pub fn confirm_close_workspace_tabs(
        &mut self,
        workspace_id: WorkspaceId,
        name: String,
        tab_count: usize,
        busy_count: usize,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete.open(
            ConfirmTarget::CloseWorkspaceTabs {
                workspace_id,
                name,
                tab_count,
                busy_count,
            },
            cx,
        );
    }

    pub fn confirm_close_window(
        &mut self,
        busy_count: usize,
        quit_app: bool,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);

        self.confirm_dont_ask_again = false;

        self.confirm_delete.open(
            ConfirmTarget::CloseWindow {
                busy_count,
                quit_app,
            },
            cx,
        );
    }

    pub fn confirm_fork_turn(
        &mut self,
        chat_id: ChatId,
        turn: u32,
        preview: Option<SharedString>,
        is_latest_turn: bool,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);

        self.confirm_delete.open(
            ConfirmTarget::ForkTurn {
                chat_id,
                turn,
                preview,
                is_latest_turn,
            },
            cx,
        );
    }

    pub fn confirm_rewind_turn(
        &mut self,
        chat_id: ChatId,
        turn: u32,
        preview: Option<SharedString>,
        capabilities: RewindCapabilities,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);

        self.rewind_scope = capabilities
            .default_scope()
            .unwrap_or(RewindScope::ConversationOnly);

        self.confirm_delete.open(
            ConfirmTarget::RewindTurn {
                chat_id,
                turn,
                preview,
                capabilities,
            },
            cx,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn confirm_cache_expired_send(
        &mut self,
        chat_id: ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        elapsed_ms: u64,
        ttl_minutes: u32,
        cx: &mut Context<Self>,
    ) {
        self.add_workspace.close_immediately(cx);
        self.quick_search.close_immediately(cx);
        self.settings.close_immediately(cx);
        self.image_lightbox.close_immediately(cx);

        self.confirm_delete.open(
            ConfirmTarget::CacheExpiredSend {
                chat_id,
                text,
                attachments,
                references,
                steer,
                elapsed_ms,
                ttl_minutes,
            },
            cx,
        );
    }

    pub fn dismiss_cache_expired_confirm_if_chat_mismatch(
        &mut self,
        active_chat_id: Option<&ChatId>,
        cx: &mut Context<Self>,
    ) {
        let should_dismiss = matches!(
            self.confirm_delete.current(),
            Some((ConfirmTarget::CacheExpiredSend { chat_id, .. }, _))
                if active_chat_id != Some(chat_id)
        );

        if should_dismiss {
            self.dismiss_confirm(cx);
        }
    }

    pub fn set_rewind_scope(&mut self, scope: RewindScope, cx: &mut Context<Self>) {
        if self.rewind_scope != scope {
            self.rewind_scope = scope;

            cx.notify();
        }
    }

    pub fn rewind_scope(&self) -> RewindScope {
        self.rewind_scope
    }

    pub fn dismiss_confirm(&mut self, cx: &mut Context<Self>) {
        self.confirm_dont_ask_again = false;

        self.confirm_delete.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.confirm_delete,
            cx,
        );
    }

    pub fn dismiss_dialogs(&mut self, cx: &mut Context<Self>) {
        self.add_workspace.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.add_workspace,
            cx,
        );

        self.quick_search.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.quick_search,
            cx,
        );

        self.resume_session.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.resume_session,
            cx,
        );

        self.project_history.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.project_history,
            cx,
        );

        self.settings.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.settings,
            cx,
        );

        if self.onboarding_mode() == Some(OnboardingMode::Rerun) {
            self.onboarding.close(
                OverlayMotion::DIALOG_EXIT_DURATION,
                |state| &mut state.onboarding,
                cx,
            );
        }

        self.image_lightbox.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.image_lightbox,
            cx,
        );

        self.confirm_delete.close(
            OverlayMotion::DIALOG_EXIT_DURATION,
            |state| &mut state.confirm_delete,
            cx,
        );
    }

    pub fn push_toast(
        &mut self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        description: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.toasts.update(cx, |queue, cx| {
            queue.push(tone, title, description, cx);
        });
    }
}

/// Top-level application view hosted by the main desktop window.
pub struct MainView {
    focus_handle: FocusHandle,
    confirm_focus_handle: FocusHandle,
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    updater: Entity<UpdaterController>,
    layout_slice: ShellLayoutSlice,
    last_busy_chat_count: usize,
    topbar: Entity<TopbarView>,
    sidebar: Entity<SidebarView>,
    workspace_view: Entity<WorkspaceView>,
    feed_view: Entity<FeedView>,
    preview_view: Entity<ContentView>,
    quick_search: Entity<QuickSearchDialog>,
    resume_session: Entity<ResumeSessionDialog>,
    project_history: Entity<ProjectHistoryDialog>,
    settings_dialog: Entity<SettingsDialog>,
    onboarding_dialog: Entity<OnboardingDialog>,
    image_lightbox: Entity<ImageLightboxView>,
    ws_path_input: Entity<TextInputView>,
    ws_name_input: Entity<TextInputView>,
    add_workspace_was_open: bool,
    quick_search_was_open: bool,
    resume_session_was_open: bool,
    project_history_was_open: bool,
    settings_was_open: bool,
    onboarding_was_open: bool,
    image_lightbox_was_open: bool,
    image_lightbox_was_mounted: bool,
    confirm_was_open: bool,
    animate_sidebar: bool,
    allow_window_close: Rc<Cell<bool>>,
    window_bounds_save_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    /// Creates the root view backed by the default persistent desktop data directory.
    pub fn new(started_at: Instant, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let bridge = RuntimeBridge::open_default().unwrap_or_else(|_| {
            let fallback = env::temp_dir().join("niumadev-fallback");

            RuntimeBridge::open_in_memory(&fallback)
                .expect("in-memory fallback storage should open")
        });

        Self::new_with_bridge(started_at, bridge, window, cx)
    }

    /// Creates the root view with a caller-supplied `RuntimeBridge` (used by isolated tests).
    pub fn new_with_bridge(
        started_at: Instant,
        bridge: RuntimeBridge,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updater_config = UpdaterRuntimeConfig::for_app(bridge.data_dir());

        Self::new_with_bridge_and_updater_config(started_at, bridge, updater_config, window, cx)
    }

    /// Creates the root view with a caller-supplied `RuntimeBridge` and `UpdaterRuntimeConfig`.
    pub fn new_with_bridge_and_updater_config(
        started_at: Instant,
        bridge: RuntimeBridge,
        updater_config: UpdaterRuntimeConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = window.appearance();
        let initial_visible = window.is_visible();
        let initial_active = window.is_window_active();
        let initial_refresh_interval = window.refresh_interval(cx);

        let hydrated = bridge
            .hydrate_initial_state()
            .expect("initial SQLite shell state should hydrate");

        let store = cx.new(|cx| AppStore::hydrate(bridge.clone(), hydrated, appearance, cx));

        store.update(cx, |store, cx| {
            store.set_display_refresh_interval(initial_refresh_interval, cx);
            store.set_window_visible(initial_visible, cx);
            store.set_window_active(initial_active, cx);
        });

        let overlays = cx.new(ShellOverlayState::new);

        let updater =
            cx.new(|cx| UpdaterController::new_with_config(store.clone(), updater_config, cx));

        let layout_slice = store.read(cx).shell_layout_slice();
        let last_busy_chat_count = store.read(cx).busy_chat_count();

        let topbar = cx.new(|cx| TopbarView::new(store.clone(), overlays.clone(), window, cx));
        let sidebar = cx.new(|cx| SidebarView::new(store.clone(), overlays.clone(), window, cx));

        let workspace_view =
            cx.new(|cx| WorkspaceView::new(store.clone(), overlays.clone(), window, cx));

        let feed_view = cx.new(|cx| FeedView::new(store.clone(), cx));
        let preview_view = cx.new(|cx| ContentView::new(store.clone(), cx));
        let quick_search = cx.new(|cx| QuickSearchDialog::new(store.clone(), overlays.clone(), cx));

        let resume_session =
            cx.new(|cx| ResumeSessionDialog::new(store.clone(), overlays.clone(), cx));

        let project_history =
            cx.new(|cx| ProjectHistoryDialog::new(store.clone(), overlays.clone(), cx));

        let settings_dialog = cx.new(|cx| {
            SettingsDialog::new(
                started_at,
                store.clone(),
                overlays.clone(),
                updater.clone(),
                cx,
            )
        });

        let onboarding_dialog =
            cx.new(|cx| OnboardingDialog::new(store.clone(), overlays.clone(), cx));

        let lightbox_loader = bridge.image_byte_loader();
        let image_lightbox = cx.new(|cx| ImageLightboxView::new(Some(lightbox_loader), cx));

        let ws_path_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "workspace.path_placeholder")));

        let ws_name_input =
            cx.new(|cx| TextInputView::new(cx).placeholder(tr!(cx, "workspace.name_placeholder")));

        let store_for_boot = store.downgrade();

        bridge.boot_async_runtime(cx, move |outcome, async_cx| {
            let _ = store_for_boot.update(async_cx, |store, cx| {
                store.mark_runtime_ready(outcome, cx);
            });
        });

        let store_sub = cx.observe(&store, |this, store, cx| {
            let (next, busy_count) = {
                let state = store.read(cx);

                (state.shell_layout_slice(), state.busy_chat_count())
            };

            let mut should_notify = false;

            if this.layout_slice != next {
                if next.sidebar_open != this.layout_slice.sidebar_open {
                    this.animate_sidebar = true;
                } else if next.sidebar_width_px != this.layout_slice.sidebar_width_px {
                    this.animate_sidebar = false;
                }

                this.layout_slice = next;
                should_notify = true;
            }

            if this.last_busy_chat_count != busy_count {
                this.last_busy_chat_count = busy_count;

                if this.updater.read(cx).should_show_floating_card() {
                    should_notify = true;
                }
            }

            if should_notify {
                cx.notify();
            }
        });

        let updater_sub = cx.observe(&updater, |_this, _updater, cx| cx.notify());

        let overlay_sub = cx.observe_in(&overlays, window, |this, overlays, window, cx| {
            let (
                add_ws_open,
                search_open,
                resume_open,
                resume_ws,
                history_open,
                history_ws_id,
                settings_open,
                onboarding_open,
                onboarding_mode,
                lightbox_open,
                lightbox_mounted,
                lightbox_req,
                confirm_open,
            ) = {
                let state = overlays.read(cx);

                (
                    state.is_add_workspace_open(),
                    state.is_quick_search_open(),
                    state.is_resume_session_open(),
                    state.resume_session_workspace_id().cloned(),
                    state.is_project_history_open(),
                    state.project_history_workspace_id().cloned(),
                    state.is_settings_open(),
                    state.is_onboarding_open(),
                    state.onboarding_mode(),
                    state.is_image_lightbox_open(),
                    state.is_image_lightbox_mounted(),
                    state.image_lightbox_payload().cloned(),
                    state.is_confirm_open(),
                )
            };

            if add_ws_open && !this.add_workspace_was_open {
                let handle = this.ws_path_input.focus_handle(cx);

                window.focus(&handle, cx);
            }

            if search_open && !this.quick_search_was_open {
                this.quick_search.update(cx, |dialog, cx| {
                    dialog.reset_and_focus(window, cx);
                });
            }

            if resume_open
                && !this.resume_session_was_open
                && let Some(workspace_id) = resume_ws
            {
                this.resume_session.update(cx, |dialog, cx| {
                    dialog.open_and_focus(workspace_id, window, cx);
                });
            }

            if history_open
                && !this.project_history_was_open
                && let Some(ws_id) = history_ws_id
            {
                this.project_history.update(cx, |dialog, cx| {
                    dialog.reset_and_focus(ws_id, window, cx);
                });
            }

            if settings_open && !this.settings_was_open {
                this.settings_dialog.update(cx, |dialog, cx| {
                    dialog.focus_on_open(window, cx);
                });
            }

            if onboarding_open
                && !this.onboarding_was_open
                && let Some(mode) = onboarding_mode
            {
                this.onboarding_dialog.update(cx, |dialog, cx| {
                    dialog.open_and_focus(mode, window, cx);
                });
            }

            if lightbox_open && !this.image_lightbox_was_open {
                if let Some(payload) = lightbox_req {
                    this.image_lightbox.update(cx, |lightbox, cx| {
                        lightbox.open_payload(payload, cx);
                    });
                }

                let handle = this.image_lightbox.focus_handle(cx);

                window.focus(&handle, cx);
            } else if !lightbox_open && this.image_lightbox_was_open {
                this.image_lightbox.update(cx, |lightbox, cx| {
                    lightbox.set_open(false, cx);
                });
            }

            if confirm_open && !this.confirm_was_open {
                window.focus(&this.confirm_focus_handle, cx);
            }

            if !lightbox_mounted && this.image_lightbox_was_mounted {
                this.image_lightbox.update(cx, |lightbox, cx| {
                    lightbox.release_resources(cx);
                });
            }

            let any_was_open = this.add_workspace_was_open
                || this.quick_search_was_open
                || this.resume_session_was_open
                || this.project_history_was_open
                || this.settings_was_open
                || this.onboarding_was_open
                || this.image_lightbox_was_open
                || this.confirm_was_open;

            let any_is_open = add_ws_open
                || search_open
                || resume_open
                || history_open
                || settings_open
                || onboarding_open
                || lightbox_open
                || confirm_open;

            if any_was_open && !any_is_open {
                window.focus(&this.focus_handle, cx);
            }

            this.add_workspace_was_open = add_ws_open;
            this.quick_search_was_open = search_open;
            this.resume_session_was_open = resume_open;
            this.project_history_was_open = history_open;
            this.settings_was_open = settings_open;
            this.onboarding_was_open = onboarding_open;
            this.image_lightbox_was_open = lightbox_open;
            this.image_lightbox_was_mounted = lightbox_mounted;
            this.confirm_was_open = confirm_open;

            cx.notify();
        });

        let lightbox_sub = cx.subscribe(&image_lightbox, |this, _lb, event, cx| match event {
            ImageLightboxEvent::Close => {
                this.overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_image_lightbox(cx);
                });
            }
            ImageLightboxEvent::CopySuccess => {
                this.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "lightbox.image_copied"),
                        None,
                        cx,
                    );
                });
            }
            ImageLightboxEvent::SourceCopied => {
                this.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "lightbox.source_copied"),
                        None,
                        cx,
                    );
                });
            }
            ImageLightboxEvent::CopyFailed(err) => {
                this.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "lightbox.image_copy_failed"),
                        Some(err.clone()),
                        cx,
                    );
                });
            }
            ImageLightboxEvent::OpenFile(path) => {
                cx.open_with_system(path);
            }
            ImageLightboxEvent::RevealFile(path) => {
                cx.reveal_path(path);
            }
        });

        let toast_queue = overlays.read(cx).toasts.clone();
        let toast_sub = cx.observe(&toast_queue, |_this, _toasts, cx| cx.notify());

        let ws_submit_sub = cx.subscribe_in(
            &ws_path_input,
            window,
            |this, _input, event, window, cx| match event {
                TextInputEvent::Submit(_) => this.submit_add_workspace(window, cx),
                TextInputEvent::Escape => {
                    this.overlays.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                }
                TextInputEvent::Changed(_) => {}
            },
        );

        let ws_name_submit_sub = cx.subscribe_in(
            &ws_name_input,
            window,
            |this, _input, event, window, cx| match event {
                TextInputEvent::Submit(_) => this.submit_add_workspace(window, cx),
                TextInputEvent::Escape => {
                    this.overlays.update(cx, |overlays, cx| {
                        overlays.dismiss_dialogs(cx);
                    });
                }
                TextInputEvent::Changed(_) => {}
            },
        );

        let store_for_appearance = store.clone();

        let appearance_sub = window.observe_window_appearance(move |window, cx| {
            let next_appearance = window.appearance();

            store_for_appearance.update(cx, |store, cx| {
                store.set_system_appearance(next_appearance, cx);
            });
        });

        let store_for_visibility = store.clone();
        let workspace_for_visibility = workspace_view.clone();
        let sidebar_for_visibility = sidebar.clone();
        let feed_for_visibility = feed_view.clone();

        let visibility_sub = window.observe_window_visibility(move |visibility, _window, cx| {
            let visible = visibility.is_visible();

            store_for_visibility.update(cx, |store, cx| {
                store.set_window_visible(visible, cx);
            });

            workspace_for_visibility.update(cx, |pane, cx| {
                pane.set_window_visible(visible, cx);
            });

            sidebar_for_visibility.update(cx, |pane, cx| {
                pane.set_window_visible(visible, cx);
            });

            feed_for_visibility.update(cx, |pane, cx| {
                pane.set_window_visible(visible, cx);
            });
        });

        let store_for_display = store.clone();
        let workspace_for_display = workspace_view.clone();

        let display_sub = window.observe_window_display(move |window, cx| {
            let interval = window.refresh_interval(cx);

            store_for_display.update(cx, |store, cx| {
                store.set_display_refresh_interval(interval, cx);
            });

            workspace_for_display.update(cx, |pane, cx| {
                pane.set_display_refresh_interval(interval, cx);
            });
        });

        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            let active = window.is_window_active();

            this.store.update(cx, |store, cx| {
                store.set_window_active(active, cx);
            });

            this.workspace_view.update(cx, |pane, cx| {
                pane.set_window_active(active, cx);
            });
        });

        let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
            let Some(bounds) = capture_window_bounds(window) else {
                return;
            };

            let store = this.store.downgrade();

            this.window_bounds_save_task = Some(cx.spawn(async move |_this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(300))
                    .await;

                let _ = store.update(cx, |store, _| {
                    store.set_window_bounds(bounds);
                });
            }));
        });

        let allow_window_close = Rc::new(Cell::new(false));
        let allow_close_hook = Rc::clone(&allow_window_close);
        let store_for_close = store.clone();
        let overlays_for_close = overlays.clone();

        window.on_window_should_close(cx, move |window, cx| {
            if let Some(bounds) = capture_window_bounds(window) {
                store_for_close.update(cx, |store, _| {
                    store.set_window_bounds(bounds);
                });
            }

            if allow_close_hook.get() {
                let bridge = store_for_close.read(cx).bridge();

                bridge.shutdown_all_terminals();

                if cx.platform_info().os != OperatingSystem::Mac {
                    let _ = bridge.cleanup_temporary_workspaces();
                }

                return true;
            }

            let (busy_count, confirm_pref) = {
                let state = store_for_close.read(cx);

                (
                    state.busy_tab_count(),
                    state.preferences().confirm_before_close_window,
                )
            };

            if busy_count == 0 && !confirm_pref {
                let bridge = store_for_close.read(cx).bridge();

                bridge.shutdown_all_terminals();

                if cx.platform_info().os != OperatingSystem::Mac {
                    let _ = bridge.cleanup_temporary_workspaces();
                }

                return true;
            }

            overlays_for_close.update(cx, |overlays, cx| {
                overlays.confirm_close_window(busy_count, false, cx);
            });

            false
        });

        let quit_sub = cx.on_app_quit(|this, cx| {
            let bridge = this.store.read(cx).bridge().clone();

            bridge.shutdown_all_terminals();

            let _ = bridge.cleanup_temporary_workspaces();

            async {}
        });

        let focus_handle = cx.focus_handle();
        let confirm_focus_handle = cx.focus_handle();

        window.focus(&focus_handle, cx);

        #[cfg(not(test))]
        {
            let store_profiles = store.clone();
            let detect_task = Tokio::spawn(cx, detect_terminal_profiles());

            cx.spawn(async move |_weak, cx| {
                let Ok(detected) = detect_task.await else {
                    return;
                };

                store_profiles.update(cx, |store, cx| {
                    store.set_detected_terminal_profiles(detected, cx);
                });
            })
            .detach();
        }

        #[cfg(not(test))]
        {
            let mut activation_rx = subscribe_notification_activations();

            let store_notify = store.clone();

            cx.spawn_in(window, async move |_weak, cx| {
                while let Some(chat_id) = activation_rx.recv().await {
                    let _ = cx.update(|window, cx| {
                        if let Some(chat_id) = chat_id {
                            store_notify.update(cx, |store, cx| {
                                store.select_chat(&chat_id, cx);
                            });
                        }

                        window.activate_window();
                        cx.activate(true);
                    });
                }
            })
            .detach();
        }

        #[cfg(not(test))]
        {
            let mut cli_rx = subscribe_cli_actions();

            let store_cli = store.clone();
            let overlays_cli = overlays.clone();

            cx.spawn_in(window, async move |_weak, cx| {
                while let Some(action) = cli_rx.recv().await {
                    let _ = cx.update(|window, cx| {
                        match action {
                            CliAction::Activate => {}
                            CliAction::Open { path } => {
                                if path.is_dir() {
                                    let opened = store_cli.update(cx, |store, cx| {
                                        store.open_directory_from_shell(&path, cx)
                                    });

                                    match opened {
                                        Ok(_) => {
                                            overlays_cli.update(cx, |overlays, cx| {
                                                overlays.close_non_onboarding_modals(cx);
                                            });
                                        }
                                        Err(err) => {
                                            warn!(
                                                ?err,
                                                path = %path.display(),
                                                "failed to open directory from shell integration"
                                            );
                                        }
                                    }
                                } else {
                                    warn!(
                                        path = %path.display(),
                                        "ignoring non-directory shell open request"
                                    );
                                }
                            }
                        }

                        window.activate_window();
                        cx.activate(true);
                    });
                }
            })
            .detach();
        }

        #[cfg(not(test))]
        let onboarding_was_open = if store.read(cx).should_show_onboarding_on_startup() {
            overlays.update(cx, |overlays, cx| {
                overlays.open_onboarding(OnboardingMode::FirstLaunch, cx);
            });

            onboarding_dialog.update(cx, |dialog, cx| {
                dialog.open_and_focus(OnboardingMode::FirstLaunch, window, cx);
            });

            true
        } else {
            false
        };

        #[cfg(test)]
        let onboarding_was_open = false;

        Self {
            focus_handle,
            confirm_focus_handle,
            store,
            overlays,
            updater,
            layout_slice,
            last_busy_chat_count,
            topbar,
            sidebar,
            workspace_view,
            feed_view,
            preview_view,
            quick_search,
            resume_session,
            project_history,
            settings_dialog,
            onboarding_dialog,
            image_lightbox,
            ws_path_input,
            ws_name_input,
            add_workspace_was_open: false,
            quick_search_was_open: false,
            resume_session_was_open: false,
            project_history_was_open: false,
            settings_was_open: false,
            onboarding_was_open,
            image_lightbox_was_open: false,
            image_lightbox_was_mounted: false,
            confirm_was_open: false,
            animate_sidebar: false,
            allow_window_close,
            window_bounds_save_task: None,
            _subscriptions: vec![
                store_sub,
                updater_sub,
                overlay_sub,
                lightbox_sub,
                toast_sub,
                ws_submit_sub,
                ws_name_submit_sub,
                appearance_sub,
                visibility_sub,
                display_sub,
                activation_sub,
                bounds_sub,
                quit_sub,
            ],
        }
    }

    /// Prompts for confirmation when active tasks are running or `confirm_before_close_window`
    /// is enabled; otherwise saves window bounds and closes the window or quits the app.
    pub fn request_window_close(
        &mut self,
        quit_app: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_window_bounds(window, cx);

        let (busy_count, confirm_pref) = {
            let state = self.store.read(cx);

            (
                state.busy_tab_count(),
                state.preferences().confirm_before_close_window,
            )
        };

        if busy_count > 0 || confirm_pref {
            self.overlays.update(cx, |overlays, cx| {
                overlays.confirm_close_window(busy_count, quit_app, cx);
            });

            return;
        }

        self.perform_confirmed_window_close(quit_app, window, cx);
    }

    pub(crate) fn request_close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        enum ActiveCloseTarget {
            Terminal {
                id: TerminalId,
                title: String,
                is_busy: bool,
                confirm_pref: bool,
            },
            Chat {
                id: ChatId,
                title: String,
                is_busy: bool,
                confirm_pref: bool,
            },
            None,
        }

        let target = {
            let state = self.store.read(cx);
            let confirm_pref = state.preferences().confirm_before_close_tab;

            if let Some(term) = state.active_terminal() {
                let profiles = state.merged_terminal_profiles();
                let fallback = tr!(cx, "terminal.default_title").to_string();

                ActiveCloseTarget::Terminal {
                    id: term.id.clone(),
                    title: term.display_title(&profiles, &fallback),
                    is_busy: term.is_busy_or_spawning(),
                    confirm_pref,
                }
            } else if let Some(chat) = state.active_chat() {
                let is_busy = is_chat_busy(chat)
                    || state
                        .chat_drawer(&chat.chat_id)
                        .is_some_and(TerminalSummary::is_busy_or_spawning);

                ActiveCloseTarget::Chat {
                    id: chat.chat_id.clone(),
                    title: display_chat_title(&chat.title, cx).to_string(),
                    is_busy,
                    confirm_pref,
                }
            } else {
                ActiveCloseTarget::None
            }
        };

        match target {
            ActiveCloseTarget::Terminal {
                id,
                title,
                is_busy,
                confirm_pref,
            } => {
                if is_busy || confirm_pref {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.confirm_close_terminal(id, title, is_busy, cx);
                    });
                } else if let Err(err) = self
                    .store
                    .update(cx, |store, cx| store.close_terminal_tab(&id, cx))
                {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Close failed",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
            ActiveCloseTarget::Chat {
                id,
                title,
                is_busy,
                confirm_pref,
            } => {
                if is_busy || confirm_pref {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.confirm_close_chat(id, title, is_busy, cx);
                    });
                } else if let Err(err) = self
                    .store
                    .update(cx, |store, cx| store.close_chat_tab(&id, cx))
                {
                    self.overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            "Close failed",
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
            ActiveCloseTarget::None => {
                self.request_window_close(false, window, cx);
            }
        }
    }

    fn create_terminal_or_prompt_workspace(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_add_workspace(cx);
            });

            return;
        }

        let result = self.store.update(cx, |store, cx| {
            store.create_terminal_tab(None, None, None, cx)
        });

        if let Err(err) = result {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    tr!(cx, "terminal.spawn_failed_toast"),
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            });
        }
    }

    fn toggle_active_chat_drawer(&mut self, cx: &mut Context<Self>) {
        let active_chat_id = self
            .store
            .read(cx)
            .active_chat()
            .filter(|chat| !chat.hibernated)
            .map(|chat| chat.chat_id.clone());

        let Some(chat_id) = active_chat_id else {
            return;
        };

        let result = self
            .store
            .update(cx, |store, cx| store.toggle_chat_drawer(&chat_id, cx));

        if let Err(err) = result {
            self.overlays.update(cx, |overlays, cx| {
                overlays.push_toast(
                    ToastTone::Error,
                    tr!(cx, "terminal.spawn_failed_toast"),
                    Some(SharedString::from(err.to_string())),
                    cx,
                );
            });
        }
    }

    fn flush_window_bounds(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.window_bounds_save_task = None;

        if let Some(bounds) = capture_window_bounds(window) {
            self.store.update(cx, |store, _| {
                store.set_window_bounds(bounds);
            });
        }
    }

    fn perform_confirmed_window_close(
        &mut self,
        quit_app: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.flush_window_bounds(window, cx);

        let bridge = self.store.read(cx).bridge();

        bridge.shutdown_all_terminals();

        if quit_app || cx.platform_info().os != OperatingSystem::Mac {
            let _ = bridge.cleanup_temporary_workspaces();
        }

        self.allow_window_close.set(true);

        if quit_app {
            cx.quit();

            return;
        }

        window.remove_window();

        if cx.platform_info().os != OperatingSystem::Mac && cx.windows().is_empty() {
            cx.quit();
        }
    }

    pub fn store(&self) -> &Entity<AppStore> {
        &self.store
    }

    pub fn active_surface(&self, cx: &App) -> ActiveSurface {
        self.store.read(cx).active_surface()
    }

    pub fn set_surface(&self, surface: ActiveSurface, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.set_surface(surface, cx);
        });
    }

    pub fn toggle_quick_appearance(&self, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.toggle_quick_appearance(cx);
        });
    }

    pub fn toggle_locale(&self, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.toggle_locale(cx);
        });
    }

    pub fn tokio_ready(&self, cx: &App) -> bool {
        self.preview_view.read(cx).tokio_ready()
    }

    #[cfg(test)]
    pub(crate) fn topbar(&self) -> &Entity<TopbarView> {
        &self.topbar
    }

    #[cfg(test)]
    pub(crate) fn topbar_render_count(&self, cx: &App) -> usize {
        self.topbar.read(cx).render_count()
    }

    #[cfg(test)]
    pub(crate) fn sidebar(&self) -> &Entity<SidebarView> {
        &self.sidebar
    }

    #[cfg(test)]
    pub(crate) fn sidebar_render_count(&self, cx: &App) -> usize {
        self.sidebar.read(cx).render_count()
    }

    #[cfg(test)]
    pub(crate) fn workspace_view(&self) -> &Entity<WorkspaceView> {
        &self.workspace_view
    }

    #[cfg(test)]
    pub(crate) fn overlays(&self) -> &Entity<ShellOverlayState> {
        &self.overlays
    }

    #[cfg(test)]
    pub(crate) fn quick_search(&self) -> &Entity<QuickSearchDialog> {
        &self.quick_search
    }

    #[cfg(test)]
    pub(crate) fn resume_session_dialog(&self) -> &Entity<ResumeSessionDialog> {
        &self.resume_session
    }

    #[cfg(test)]
    pub(crate) fn project_history(&self) -> &Entity<ProjectHistoryDialog> {
        &self.project_history
    }

    #[cfg(test)]
    pub(crate) fn settings_dialog(&self) -> &Entity<SettingsDialog> {
        &self.settings_dialog
    }

    #[cfg(test)]
    pub(crate) fn onboarding_dialog(&self) -> &Entity<OnboardingDialog> {
        &self.onboarding_dialog
    }

    #[cfg(test)]
    pub(crate) fn image_lightbox(&self) -> &Entity<ImageLightboxView> {
        &self.image_lightbox
    }

    #[cfg(test)]
    pub(crate) fn updater(&self) -> &Entity<UpdaterController> {
        &self.updater
    }

    fn create_chat_or_prompt_workspace(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_add_workspace(cx);
            });

            return;
        }

        let result = self
            .store
            .update(cx, |store, cx| store.create_chat(None, None, None, cx));

        match result {
            Ok(_) => {
                let handle = self.workspace_view.read(cx).composer_focus_handle(cx);

                window.focus(&handle, cx);
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        "Failed to create conversation",
                        Some(err.to_string().into()),
                        cx,
                    );
                });
            }
        }
    }

    fn browse_workspace_directory(&self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = tr!(cx, "workspace.add");

        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(prompt),
            file_types: Vec::new(),
        });

        let path_input = self.ws_path_input.clone();

        cx.spawn_in(window, async move |_this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };

            let Some(chosen) = paths.into_iter().next() else {
                return;
            };

            let display = chosen.to_string_lossy().into_owned();

            let _ = cx.update(|window, cx| {
                path_input.update(cx, |input, cx| {
                    input.set_text(display, window, cx);

                    let handle = input.focus_handle(cx);

                    window.focus(&handle, cx);
                });
            });
        })
        .detach();
    }

    fn submit_add_workspace(&mut self, window: &Window, cx: &mut Context<Self>) {
        let path = self.ws_path_input.read(cx).text().trim().to_string();
        let name = self.ws_name_input.read(cx).text().trim().to_string();
        let name_opt = (!name.is_empty()).then_some(name);

        let result = self
            .store
            .update(cx, |store, cx| store.add_workspace(path, name_opt, cx));

        match result {
            Ok(workspace) => {
                self.ws_path_input
                    .update(cx, |input, cx| input.clear(window, cx));

                self.ws_name_input
                    .update(cx, |input, cx| input.clear(window, cx));

                self.overlays.update(cx, |overlays, cx| {
                    overlays.dismiss_dialogs(cx);

                    overlays.push_toast(
                        ToastTone::Success,
                        tr!(cx, "workspace.added_toast"),
                        Some(SharedString::from(workspace.name)),
                        cx,
                    );
                });
            }
            Err(err) => {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "workspace.invalid_toast"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        }
    }

    fn render_overlays(&self, cx: &Context<Self>) -> OverlayHost {
        let overlays_ref = self.overlays.read(cx);
        let toasts = overlays_ref.toasts.clone();
        let quick_search_mounted = overlays_ref.quick_search.is_mounted();
        let resume_session_mounted = overlays_ref.resume_session.is_mounted();
        let project_history_mounted = overlays_ref.project_history.is_mounted();
        let settings_mounted = overlays_ref.settings.is_mounted();
        let onboarding_mounted = overlays_ref.onboarding.is_mounted();
        let lightbox_mounted = overlays_ref.image_lightbox.is_mounted();
        let add_workspace = overlays_ref.add_workspace.current().map(|(_, open)| open);

        let confirm_delete = overlays_ref
            .confirm_delete
            .current()
            .map(|(target, open)| (target.clone(), open));

        let mut host = OverlayHost::new();

        if onboarding_mounted {
            host = host.mount(OverlayLayer::Dialog, self.onboarding_dialog.clone());
        } else if quick_search_mounted {
            host = host.mount(OverlayLayer::Dialog, self.quick_search.clone());
        } else if resume_session_mounted {
            host = host.mount(OverlayLayer::Dialog, self.resume_session.clone());
        } else if project_history_mounted {
            host = host.mount(OverlayLayer::Dialog, self.project_history.clone());
        } else if settings_mounted {
            host = host.mount(OverlayLayer::Dialog, self.settings_dialog.clone());
        } else if lightbox_mounted {
            host = host.mount(OverlayLayer::Lightbox, self.image_lightbox.clone());
        } else if let Some(is_open) = add_workspace {
            let overlays_close = self.overlays.clone();
            let overlays_cancel = self.overlays.clone();
            let this_submit = cx.entity().clone();
            let this_browse = cx.entity().clone();
            let path_input = self.ws_path_input.clone();
            let name_input = self.ws_name_input.clone();

            let modal =
                ModalDialog::new("add-workspace-modal")
                    .open(is_open)
                    .width(px(480.0))
                    .title(tr!(cx, "workspace.add"))
                    .subtitle(tr!(cx, "workspace.add_subtitle"))
                    .body(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(cx.theme().fg_secondary)
                                            .child(tr!(cx, "workspace.directory_path")),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(div().flex_1().min_w_0().child(path_input))
                                            .child(
                                                Button::new(
                                                    "add-workspace-browse",
                                                    tr!(cx, "workspace.browse"),
                                                )
                                                .size(UiSize::Md)
                                                .secondary()
                                                .icon(IconName::Folder)
                                                .on_click(move |_event, window, cx| {
                                                    this_browse.update(cx, |this, cx| {
                                                        this.browse_workspace_directory(window, cx);
                                                    });
                                                }),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(cx.theme().fg_secondary)
                                            .child(tr!(cx, "workspace.display_name")),
                                    )
                                    .child(name_input),
                            ),
                    )
                    .footer(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("add-workspace-cancel", tr!(cx, "common.cancel"))
                                    .secondary()
                                    .on_click(move |_event, _window, cx| {
                                        overlays_cancel.update(cx, |overlays, cx| {
                                            overlays.dismiss_dialogs(cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new("add-workspace-confirm", tr!(cx, "workspace.add"))
                                    .primary()
                                    .on_click(move |_event, window, cx| {
                                        this_submit.update(cx, |this, cx| {
                                            this.submit_add_workspace(window, cx);
                                        });
                                    }),
                            ),
                    )
                    .on_close(move |_window, cx| {
                        overlays_close.update(cx, |overlays, cx| {
                            overlays.dismiss_dialogs(cx);
                        });
                    });

            host = host.mount(OverlayLayer::Dialog, modal);
        }

        if let Some((target, is_open)) = confirm_delete {
            let confirm_focus = self.confirm_focus_handle.clone();
            let dont_ask_again = self.overlays.read(cx).confirm_dont_ask_again();

            match target {
                ConfirmTarget::DeleteChat { chat_id, title } => {
                    let store_del = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();

                    let confirm = ConfirmDialog::new(
                        "confirm-delete-chat",
                        tr!(cx, "confirm.delete_chat_title"),
                        tr!(cx, "confirm.delete_chat_message", title = title),
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "common.delete"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(ConfirmTone::Danger)
                    .focus_handle(confirm_focus)
                    .on_confirm(move |_window, cx| {
                        let result =
                            store_del.update(cx, |store, cx| store.delete_chat(&chat_id, cx));

                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);

                            if let Err(err) = result {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    "Delete failed",
                                    Some(SharedString::from(err.to_string())),
                                    cx,
                                );
                            }
                        });
                    })
                    .on_cancel(move |_window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::DeleteWorkspace { workspace_id, name } => {
                    let store_del = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();

                    let confirm = ConfirmDialog::new(
                        "confirm-delete-workspace",
                        tr!(cx, "confirm.delete_workspace_title", name = name),
                        tr!(cx, "confirm.delete_workspace_message"),
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "common.delete"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(ConfirmTone::Danger)
                    .focus_handle(confirm_focus)
                    .on_confirm(move |_window, cx| {
                        let result = store_del
                            .update(cx, |store, cx| store.delete_workspace(&workspace_id, cx));

                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);

                            if let Err(err) = result {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    "Remove failed",
                                    Some(SharedString::from(err.to_string())),
                                    cx,
                                );
                            }
                        });
                    })
                    .on_cancel(move |_window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::HibernateChat { chat_id, title } => {
                    let store_hib = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();

                    let confirm = ConfirmDialog::new(
                        "confirm-hibernate-chat",
                        tr!(cx, "confirm.hibernate_chat_title"),
                        tr!(cx, "confirm.hibernate_chat_message", title = title),
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.hibernate_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(ConfirmTone::Warning)
                    .focus_handle(confirm_focus)
                    .on_confirm(move |_window, cx| {
                        store_hib.update(cx, |store, cx| {
                            store.hibernate_chat(&chat_id, cx);
                        });

                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    })
                    .on_cancel(move |_window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::ArchiveChat { chat_id, title } => {
                    let store_arch = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();

                    let confirm = ConfirmDialog::new(
                        "confirm-archive-chat",
                        tr!(cx, "confirm.archive_chat_title"),
                        tr!(cx, "confirm.archive_chat_message", title = title),
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.archive_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(ConfirmTone::Warning)
                    .focus_handle(confirm_focus)
                    .on_confirm(move |_window, cx| {
                        let result =
                            store_arch.update(cx, |store, cx| store.archive_chat(&chat_id, cx));

                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);

                            match result {
                                Ok(()) => {
                                    overlays.push_toast(
                                        ToastTone::Success,
                                        tr!(cx, "chat.archived_toast"),
                                        None,
                                        cx,
                                    );
                                }
                                Err(err) => {
                                    overlays.push_toast(
                                        ToastTone::Error,
                                        "Archive failed",
                                        Some(SharedString::from(err.to_string())),
                                        cx,
                                    );
                                }
                            }
                        });
                    })
                    .on_cancel(move |_window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::CloseChat {
                    chat_id,
                    title,
                    is_busy,
                } => {
                    let store_close = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();
                    let overlays_check = self.overlays.clone();

                    let message = if is_busy {
                        tr!(cx, "confirm.close_chat_busy_message", title = title)
                    } else {
                        tr!(cx, "confirm.close_chat_message", title = title)
                    };

                    let mut confirm = ConfirmDialog::new(
                        "confirm-close-chat",
                        tr!(cx, "confirm.close_chat_title"),
                        message,
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.close_tab_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(if is_busy {
                        ConfirmTone::Warning
                    } else {
                        ConfirmTone::Neutral
                    })
                    .focus_handle(confirm_focus);

                    if !is_busy {
                        confirm = confirm.checkbox(
                            tr!(cx, "confirm.dont_ask_again"),
                            dont_ask_again,
                            move |&checked, _window, cx| {
                                overlays_check.update(cx, |overlays, cx| {
                                    overlays.set_confirm_dont_ask_again(checked, cx);
                                });
                            },
                        );
                    }

                    confirm = confirm
                        .on_confirm(move |_window, cx| {
                            let skip_future =
                                !is_busy && overlays_ok.read(cx).confirm_dont_ask_again();

                            let result = store_close.update(cx, |store, cx| {
                                if skip_future {
                                    store.set_confirm_before_close_tab(false, cx);
                                }

                                store.close_chat_tab(&chat_id, cx)
                            });

                            overlays_ok.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);

                                if let Err(err) = result {
                                    overlays.push_toast(
                                        ToastTone::Error,
                                        "Close failed",
                                        Some(SharedString::from(err.to_string())),
                                        cx,
                                    );
                                }
                            });
                        })
                        .on_cancel(move |_window, cx| {
                            overlays_cancel.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);
                            });
                        });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::CloseTerminal {
                    terminal_id,
                    title,
                    is_busy,
                } => {
                    let store_close = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();
                    let overlays_check = self.overlays.clone();

                    let message = if is_busy {
                        tr!(cx, "confirm.close_terminal_busy_message", title = title)
                    } else {
                        tr!(cx, "confirm.close_terminal_message", title = title)
                    };

                    let mut confirm = ConfirmDialog::new(
                        "confirm-close-terminal",
                        tr!(cx, "confirm.close_terminal_title"),
                        message,
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.close_tab_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(if is_busy {
                        ConfirmTone::Danger
                    } else {
                        ConfirmTone::Neutral
                    })
                    .focus_handle(confirm_focus);

                    if !is_busy {
                        confirm = confirm.checkbox(
                            tr!(cx, "confirm.dont_ask_again"),
                            dont_ask_again,
                            move |&checked, _window, cx| {
                                overlays_check.update(cx, |overlays, cx| {
                                    overlays.set_confirm_dont_ask_again(checked, cx);
                                });
                            },
                        );
                    }

                    confirm = confirm
                        .on_confirm(move |_window, cx| {
                            let skip_future =
                                !is_busy && overlays_ok.read(cx).confirm_dont_ask_again();

                            let result = store_close.update(cx, |store, cx| {
                                if skip_future {
                                    store.set_confirm_before_close_tab(false, cx);
                                }

                                store.close_terminal_tab(&terminal_id, cx)
                            });

                            overlays_ok.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);

                                if let Err(err) = result {
                                    overlays.push_toast(
                                        ToastTone::Error,
                                        "Close failed",
                                        Some(SharedString::from(err.to_string())),
                                        cx,
                                    );
                                }
                            });
                        })
                        .on_cancel(move |_window, cx| {
                            overlays_cancel.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);
                            });
                        });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::HibernateTerminal { terminal_id, title } => {
                    let store_hib = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();

                    let confirm = ConfirmDialog::new(
                        "confirm-hibernate-terminal",
                        tr!(cx, "confirm.hibernate_terminal_title"),
                        tr!(cx, "confirm.hibernate_terminal_message", title = title),
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.hibernate_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(ConfirmTone::Warning)
                    .focus_handle(confirm_focus)
                    .on_confirm(move |_window, cx| {
                        store_hib.update(cx, |store, cx| {
                            store.hibernate_terminal(&terminal_id, cx);
                        });

                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    })
                    .on_cancel(move |_window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::HibernateWorkspaceChats {
                    workspace_id,
                    name,
                    busy_count,
                } => {
                    let store_hib = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();

                    let confirm = ConfirmDialog::new(
                        "confirm-hibernate-workspace-chats",
                        tr!(cx, "confirm.hibernate_all_title", name = name),
                        tr!(cx, "confirm.hibernate_all_busy_message", count = busy_count),
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.hibernate_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(ConfirmTone::Warning)
                    .focus_handle(confirm_focus)
                    .on_confirm(move |_window, cx| {
                        let count = store_hib.update(cx, |store, cx| {
                            store.hibernate_workspace_chats(&workspace_id, cx)
                        });

                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);

                            if count > 0 {
                                overlays.push_toast(
                                    ToastTone::Success,
                                    tr!(cx, "workspace.hibernated_all_toast", count = count),
                                    None,
                                    cx,
                                );
                            }
                        });
                    })
                    .on_cancel(move |_window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });
                    });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::CloseWorkspaceTabs {
                    workspace_id,
                    name,
                    tab_count,
                    busy_count,
                } => {
                    let store_close = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();
                    let overlays_check = self.overlays.clone();

                    let message = if busy_count > 0 {
                        tr!(
                            cx,
                            "confirm.close_all_busy_message",
                            count = tab_count,
                            busy = busy_count
                        )
                    } else {
                        tr!(cx, "confirm.close_all_message", count = tab_count)
                    };

                    let mut confirm = ConfirmDialog::new(
                        "confirm-close-workspace-tabs",
                        tr!(cx, "confirm.close_all_title", name = name),
                        message,
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.close_all_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(if busy_count > 0 {
                        ConfirmTone::Warning
                    } else {
                        ConfirmTone::Neutral
                    })
                    .focus_handle(confirm_focus);

                    if busy_count == 0 {
                        confirm = confirm.checkbox(
                            tr!(cx, "confirm.dont_ask_again"),
                            dont_ask_again,
                            move |&checked, _window, cx| {
                                overlays_check.update(cx, |overlays, cx| {
                                    overlays.set_confirm_dont_ask_again(checked, cx);
                                });
                            },
                        );
                    }

                    confirm = confirm
                        .on_confirm(move |_window, cx| {
                            let skip_future =
                                busy_count == 0 && overlays_ok.read(cx).confirm_dont_ask_again();

                            let result = store_close.update(cx, |store, cx| {
                                if skip_future {
                                    store.set_confirm_before_close_tab(false, cx);
                                }

                                store.close_workspace_tabs(&workspace_id, cx)
                            });

                            overlays_ok.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);

                                match result {
                                    Ok(count) if count > 0 => {
                                        overlays.push_toast(
                                            ToastTone::Success,
                                            tr!(cx, "workspace.closed_all_toast", count = count),
                                            None,
                                            cx,
                                        );
                                    }
                                    Ok(_) => {}
                                    Err(err) => {
                                        overlays.push_toast(
                                            ToastTone::Error,
                                            "Close failed",
                                            Some(SharedString::from(err.to_string())),
                                            cx,
                                        );
                                    }
                                }
                            });
                        })
                        .on_cancel(move |_window, cx| {
                            overlays_cancel.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);
                            });
                        });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::CloseWindow {
                    busy_count,
                    quit_app,
                } => {
                    let this_close = cx.entity().clone();
                    let store_close = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();
                    let overlays_check = self.overlays.clone();

                    let (title, message, confirm_label) = if quit_app {
                        let msg = if busy_count > 0 {
                            tr!(cx, "confirm.quit_app_busy_message", count = busy_count)
                        } else {
                            tr!(cx, "confirm.quit_app_message")
                        };

                        (
                            tr!(cx, "confirm.quit_app_title"),
                            msg,
                            tr!(cx, "confirm.quit_app_confirm"),
                        )
                    } else {
                        let msg = if busy_count > 0 {
                            tr!(cx, "confirm.close_window_busy_message", count = busy_count)
                        } else {
                            tr!(cx, "confirm.close_window_message")
                        };

                        (
                            tr!(cx, "confirm.close_window_title"),
                            msg,
                            tr!(cx, "confirm.close_window_confirm"),
                        )
                    };

                    let mut confirm = ConfirmDialog::new("confirm-close-window", title, message)
                        .open(is_open)
                        .confirm_label(confirm_label)
                        .cancel_label(tr!(cx, "common.cancel"))
                        .tone(if busy_count > 0 {
                            ConfirmTone::Warning
                        } else {
                            ConfirmTone::Neutral
                        })
                        .focus_handle(confirm_focus);

                    if busy_count == 0 {
                        confirm = confirm.checkbox(
                            tr!(cx, "confirm.dont_ask_again"),
                            dont_ask_again,
                            move |&checked, _window, cx| {
                                overlays_check.update(cx, |overlays, cx| {
                                    overlays.set_confirm_dont_ask_again(checked, cx);
                                });
                            },
                        );
                    }

                    confirm = confirm
                        .on_confirm(move |window, cx| {
                            let skip_future =
                                busy_count == 0 && overlays_ok.read(cx).confirm_dont_ask_again();

                            if skip_future {
                                store_close.update(cx, |store, cx| {
                                    store.set_confirm_before_close_window(false, cx);
                                });
                            }

                            overlays_ok.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);
                            });

                            this_close.update(cx, |this, cx| {
                                this.perform_confirmed_window_close(quit_app, window, cx);
                            });
                        })
                        .on_cancel(move |_window, cx| {
                            overlays_cancel.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);
                            });
                        });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::ForkTurn {
                    chat_id,
                    turn,
                    preview,
                    is_latest_turn,
                } => {
                    let store_fork = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();
                    let workspace_focus = self.workspace_view.clone();

                    let message = if is_latest_turn {
                        tr!(cx, "confirm.fork_turn_latest_message", turn = turn)
                    } else {
                        tr!(cx, "confirm.fork_turn_truncated_message", turn = turn)
                    };

                    let mut confirm = ConfirmDialog::new(
                        "confirm-fork-turn",
                        tr!(cx, "confirm.fork_turn_title", turn = turn),
                        message,
                    )
                    .open(is_open)
                    .confirm_label(tr!(cx, "confirm.fork_confirm"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .tone(ConfirmTone::Neutral)
                    .focus_handle(confirm_focus);

                    if let Some(snippet) = preview {
                        confirm = confirm.detail(snippet);
                    }

                    confirm = confirm
                        .on_confirm(move |window, cx| {
                            let result = store_fork.update(cx, |store, cx| {
                                store.fork_chat_from_turn(&chat_id, Some(turn), cx)
                            });

                            overlays_ok.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);

                                match &result {
                                    Ok(_) => {
                                        overlays.push_toast(
                                            ToastTone::Success,
                                            tr!(cx, "chat.forked_toast", turn = turn),
                                            None,
                                            cx,
                                        );
                                    }
                                    Err(err) => {
                                        overlays.push_toast(
                                            ToastTone::Error,
                                            "Fork failed",
                                            Some(SharedString::from(err.to_string())),
                                            cx,
                                        );
                                    }
                                }
                            });

                            if result.is_ok() {
                                let handle = workspace_focus.read(cx).composer_focus_handle(cx);

                                window.focus(&handle, cx);
                            }
                        })
                        .on_cancel(move |_window, cx| {
                            overlays_cancel.update(cx, |overlays, cx| {
                                overlays.dismiss_confirm(cx);
                            });
                        });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
                ConfirmTarget::RewindTurn {
                    chat_id,
                    turn,
                    preview,
                    capabilities,
                } => {
                    let selected_scope = self.overlays.read(cx).rewind_scope();
                    let store_ref = self.store.clone();
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();
                    let workspace_focus = self.workspace_view.clone();

                    let run_rewind = move |scope: RewindScope,
                                           window: &mut Window,
                                           cx: &mut App| {
                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });

                        let Some((bridge, workspace_id, provider)) =
                            resolve_rewind_context(&store_ref, &chat_id, cx)
                        else {
                            overlays_ok.update(cx, |overlays, cx| {
                                overlays.push_toast(
                                    ToastTone::Error,
                                    tr!(cx, "chat.rewind_failed"),
                                    Some(SharedString::new_static(
                                        "Could not resolve conversation provider.",
                                    )),
                                    cx,
                                );
                            });

                            return;
                        };

                        let window_handle = window.window_handle();
                        let overlays_done = overlays_ok.clone();
                        let workspace_done = workspace_focus.clone();

                        bridge.rewind_chat(
                            chat_id.clone(),
                            workspace_id,
                            provider,
                            turn,
                            scope,
                            cx,
                            move |result, cx| match result {
                                Ok(outcome) => {
                                    if let Some(draft) = outcome.restored_prompt.clone() {
                                        let _ = cx.update_window(window_handle, |_, window, cx| {
                                            workspace_done.update(cx, |workspace, cx| {
                                                workspace.load_rewound_draft(&draft, window, cx);
                                            });

                                            let handle =
                                                workspace_done.read(cx).composer_focus_handle(cx);

                                            window.focus(&handle, cx);
                                        });
                                    }

                                    overlays_done.update(cx, |overlays, cx| {
                                        let msg = format_rewind_success_toast(&outcome, cx);

                                        overlays.push_toast(ToastTone::Success, msg, None, cx);
                                    });
                                }
                                Err(err) => {
                                    overlays_done.update(cx, |overlays, cx| {
                                        overlays.push_toast(
                                            ToastTone::Error,
                                            tr!(cx, "chat.rewind_failed"),
                                            Some(SharedString::from(err)),
                                            cx,
                                        );
                                    });
                                }
                            },
                        );
                    };

                    if capabilities.conversation && capabilities.files {
                        let modal = render_rewind_scope_modal(
                            is_open,
                            turn,
                            preview,
                            selected_scope,
                            self.overlays.clone(),
                            run_rewind,
                            overlays_cancel,
                            cx,
                        );

                        host = host.mount(OverlayLayer::Confirm, modal);
                    } else {
                        let scope = capabilities
                            .default_scope()
                            .unwrap_or(RewindScope::ConversationOnly);

                        let mut confirm = ConfirmDialog::new(
                            "confirm-rewind-turn",
                            tr!(cx, "confirm.rewind_turn_title", turn = turn),
                            tr!(
                                cx,
                                "confirm.rewind_turn_conversation_only_message",
                                turn = turn
                            ),
                        )
                        .open(is_open)
                        .confirm_label(tr!(cx, "confirm.rewind_confirm"))
                        .cancel_label(tr!(cx, "common.cancel"))
                        .tone(ConfirmTone::Danger)
                        .focus_handle(confirm_focus);

                        if let Some(snippet) = preview {
                            confirm = confirm.detail(snippet);
                        }

                        confirm = confirm
                            .on_confirm(move |window, cx| {
                                run_rewind(scope, window, cx);
                            })
                            .on_cancel(move |_window, cx| {
                                overlays_cancel.update(cx, |overlays, cx| {
                                    overlays.dismiss_confirm(cx);
                                });
                            });

                        host = host.mount(OverlayLayer::Confirm, confirm);
                    }
                }
                ConfirmTarget::CacheExpiredSend {
                    chat_id,
                    text,
                    attachments,
                    references,
                    steer,
                    elapsed_ms,
                    ttl_minutes,
                } => {
                    let overlays_ok = self.overlays.clone();
                    let overlays_cancel = self.overlays.clone();
                    let workspace_send = self.workspace_view.clone();
                    let workspace_cancel = self.workspace_view.clone();

                    let elapsed = format_elapsed_cache_duration(elapsed_ms, cx);
                    let ttl = format_cache_minutes_label(ttl_minutes, cx);

                    let confirm = ConfirmDialog::new(
                        "confirm-cache-expired-send",
                        tr!(cx, "composer.cache_expired_confirm_title"),
                        tr!(cx, "composer.cache_expired_confirm_message"),
                    )
                    .open(is_open)
                    .detail(tr!(
                        cx,
                        "composer.cache_expired_confirm_detail",
                        elapsed = elapsed,
                        ttl = ttl
                    ))
                    .confirm_label(tr!(cx, "composer.cache_expired_confirm_send"))
                    .cancel_label(tr!(cx, "common.cancel"))
                    .warning(true)
                    .on_confirm(move |window, cx| {
                        overlays_ok.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });

                        workspace_send.update(cx, |workspace, cx| {
                            workspace.submit_confirmed_prompt(
                                &chat_id,
                                text.clone(),
                                attachments.clone(),
                                references.clone(),
                                steer,
                                window,
                                cx,
                            );
                        });
                    })
                    .on_cancel(move |window, cx| {
                        overlays_cancel.update(cx, |overlays, cx| {
                            overlays.dismiss_confirm(cx);
                        });

                        let handle = workspace_cancel.read(cx).composer_focus_handle(cx);

                        window.focus(&handle, cx);
                    });

                    host = host.mount(OverlayLayer::Confirm, confirm);
                }
            }
        }

        let has_visible_toasts = toasts.read(cx).has_visible_entries();

        if let Some(card) = render_update_notification_card(
            self.updater.clone(),
            self.store.clone(),
            has_visible_toasts,
            cx,
        ) {
            host = host.mount(OverlayLayer::Toast, card);
        }

        if has_visible_toasts {
            host = host.mount(OverlayLayer::Toast, ToastViewport::new(toasts));
        }

        host
    }
}

impl Focusable for MainView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sidebar_open = self.layout_slice.sidebar_open;
        let sidebar_width = self.layout_slice.sidebar_width_px as f32;
        let active_surface = self.layout_slice.active_surface;

        let sidebar_target_width = if sidebar_open {
            px(sidebar_width)
        } else {
            px(0.0)
        };

        let sidebar_playback = if self.animate_sidebar {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let sidebar_entity = self.sidebar.clone();

        let animated_sidebar = div()
            .h_full()
            .flex_shrink_0()
            .overflow_hidden()
            .with_spring(
                "main-sidebar-width-spring",
                SpringAnimation::new(SIDEBAR_SPRING)
                    .to(sidebar_target_width)
                    .with_epsilon(0.5)
                    .playback(sidebar_playback),
                move |container, current_width: Pixels| {
                    let clamped = f32::from(current_width).max(0.0);

                    let mut wrapper = container
                        .debug_selector(|| "main-sidebar-animated-wrapper".to_string())
                        .w(px(clamped));

                    if clamped > 0.5 {
                        wrapper = wrapper.child(PaneSlot::width(sidebar_entity, px(sidebar_width)));
                    }

                    wrapper
                },
            );

        let mut body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(animated_sidebar);

        if sidebar_open {
            let store_live = self.store.clone();
            let store_commit = self.store.clone();

            body = body.child(
                ResizableSplit::horizontal(
                    "main-sidebar-split",
                    sidebar_width,
                    SIDEBAR_MIN_WIDTH,
                    SIDEBAR_MAX_WIDTH,
                    SIDEBAR_DEFAULT_WIDTH,
                )
                .on_resize(move |next_width, _window, cx| {
                    store_live.update(cx, |store, cx| {
                        store.set_sidebar_width_live(next_width, cx);
                    });
                })
                .on_resize_end(move |final_width, _window, cx| {
                    store_commit.update(cx, |store, cx| {
                        store.commit_sidebar_width(final_width, cx);
                    });
                }),
            );
        }

        let main_slot = match active_surface {
            ActiveSurface::Workspace => div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .size_full()
                .child(self.workspace_view.clone())
                .into_any_element(),
            ActiveSurface::Feed => PaneSlot::fill(self.feed_view.clone()).into_any_element(),
            ActiveSurface::Gallery => PaneSlot::fill(self.preview_view.clone()).into_any_element(),
        };

        body = body.child(main_slot);

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme.bg_frame)
            .font(theme.ui_font())
            .text_color(theme.fg_primary)
            .track_focus(&self.focus_handle)
            .key_context("Workspace")
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.layout_slice.active_surface != ActiveSurface::Workspace {
                    return;
                }

                if this.overlays.read(cx).has_blocking_modal()
                    || this.workspace_view.read(cx).has_pending_trust_modal()
                    || this.sidebar.read(cx).is_renaming()
                    || this.topbar.read(cx).is_renaming()
                {
                    return;
                }

                let handled = this.workspace_view.update(cx, |workspace, cx| {
                    workspace.handle_question_key_down(event, window, cx)
                });

                if handled {
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &QuickSearch, _window, cx| {
                this.overlays.update(cx, |overlays, cx| {
                    if overlays.is_quick_search_open() {
                        overlays.dismiss_dialogs(cx);
                    } else {
                        overlays.open_quick_search(cx);
                    }
                });
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, _window, cx| {
                this.overlays.update(cx, |overlays, cx| {
                    if overlays.is_settings_open() {
                        overlays.dismiss_dialogs(cx);
                    } else {
                        overlays.open_settings(cx);
                    }
                });
            }))
            .on_action(cx.listener(|this, _: &ImportSessions, _window, cx| {
                let active_ws = this.store.read(cx).active_workspace_id().cloned();

                this.overlays.update(cx, |overlays, cx| {
                    overlays.open_external_sessions_settings(active_ws, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _window, cx| {
                this.store.update(cx, |store, cx| {
                    store.toggle_sidebar(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleAppearance, _window, cx| {
                this.store.update(cx, |store, cx| {
                    store.toggle_quick_appearance(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &NewChat, window, cx| {
                this.create_chat_or_prompt_workspace(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewTerminal, _window, cx| {
                this.create_terminal_or_prompt_workspace(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleTerminalDrawer, _window, cx| {
                this.toggle_active_chat_drawer(cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                this.request_close_active_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevTab, _window, cx| {
                this.store.update(cx, |store, cx| {
                    store.cycle_workspace_tab(-1, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &NextTab, _window, cx| {
                this.store.update(cx, |store, cx| {
                    store.cycle_workspace_tab(1, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &SelectTab1, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(1, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab2, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(2, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab3, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(3, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab4, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(4, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab5, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(5, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab6, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(6, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab7, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(7, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab8, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(8, cx));
            }))
            .on_action(cx.listener(|this, _: &SelectTab9, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.select_workspace_tab_index(9, cx));
            }))
            .on_action(cx.listener(|this, _: &AddWorkspace, _window, cx| {
                this.overlays.update(cx, |overlays, cx| {
                    overlays.open_add_workspace(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &NavigateBack, _window, cx| {
                this.store.update(cx, |store, cx| {
                    store.go_back(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &NavigateForward, _window, cx| {
                this.store.update(cx, |store, cx| {
                    store.go_forward(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                this.request_window_close(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Quit, window, cx| {
                this.request_window_close(true, window, cx);
            }))
            .child(PaneSlot::height(self.topbar.clone(), px(TITLEBAR_HEIGHT)))
            .child(body)
            .child(self.render_overlays(cx))
    }
}

fn resolve_rewind_context(
    store: &Entity<AppStore>,
    chat_id: &ChatId,
    cx: &App,
) -> Option<(RuntimeBridge, WorkspaceId, ProviderConfig)> {
    let state = store.read(cx);

    let chat = state
        .chats()
        .iter()
        .find(|entry| &entry.chat_id == chat_id)?;

    let provider = state.provider_by_id(&chat.provider_id)?.clone();

    Some((state.bridge().clone(), chat.workspace_id.clone(), provider))
}

fn format_rewind_success_toast(outcome: &RewindRuntimeOutcome, cx: &App) -> SharedString {
    let turn = outcome.target_turn;
    let file_count = outcome.files_changed.as_ref().map(Vec::len);

    match outcome.scope {
        RewindScope::ConversationOnly => tr!(cx, "chat.rewound_conversation_toast", turn = turn),
        RewindScope::FilesOnly => match file_count {
            Some(count) if count > 0 => {
                tr!(
                    cx,
                    "chat.rewound_files_count_toast",
                    count = count,
                    turn = turn
                )
            }
            _ => tr!(cx, "chat.rewound_files_toast", turn = turn),
        },
        RewindScope::ConversationAndFiles => match file_count {
            Some(count) if count > 0 => {
                tr!(
                    cx,
                    "chat.rewound_both_files_toast",
                    turn = turn,
                    count = count
                )
            }
            _ => tr!(cx, "chat.rewound_both_toast", turn = turn),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn render_rewind_scope_modal(
    is_open: bool,
    turn: u32,
    preview: Option<SharedString>,
    selected_scope: RewindScope,
    overlays_scope: Entity<ShellOverlayState>,
    run_rewind: impl Fn(RewindScope, &mut Window, &mut App) + 'static,
    overlays_cancel: Entity<ShellOverlayState>,
    cx: &App,
) -> ModalDialog {
    let theme = cx.theme();
    let overlays_close = overlays_cancel.clone();

    let mut body = div().flex().flex_col().gap(px(10.0)).child(
        div()
            .text_size(px(13.0))
            .line_height(px(19.0))
            .text_color(theme.fg_secondary)
            .child(tr!(
                cx,
                "confirm.rewind_turn_choose_scope_message",
                turn = turn
            )),
    );

    if let Some(snippet) = preview {
        body = body.child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(theme.border_subtle)
                .bg(theme.bg_control)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(theme.fg_primary)
                .child(snippet),
        );
    }

    let options = [
        (
            RewindScope::ConversationAndFiles,
            "both",
            tr!(cx, "confirm.rewind_scope_both_title"),
            tr!(cx, "confirm.rewind_scope_both_desc", turn = turn),
        ),
        (
            RewindScope::ConversationOnly,
            "conversation",
            tr!(cx, "confirm.rewind_scope_conversation_title"),
            tr!(cx, "confirm.rewind_scope_conversation_desc", turn = turn),
        ),
        (
            RewindScope::FilesOnly,
            "files",
            tr!(cx, "confirm.rewind_scope_files_title"),
            tr!(cx, "confirm.rewind_scope_files_desc", turn = turn),
        ),
    ];

    let mut scope_list = div().flex().flex_col().gap(px(6.0));

    for (scope, slug, title, desc) in options {
        let active = selected_scope == scope;
        let overlays_click = overlays_scope.clone();

        let border_color = if active {
            theme.accent
        } else {
            theme.border_subtle
        };

        let bg = if active {
            theme.accent.opacity(0.10)
        } else {
            theme.bg_control
        };

        let hover_bg = theme.bg_control_hover;

        scope_list = scope_list.child(
            div()
                .id(SharedString::from(format!("rewind-scope-opt-{slug}")))
                .debug_selector(move || format!("rewind-scope:{slug}"))
                .flex()
                .items_start()
                .gap(px(10.0))
                .px(px(12.0))
                .py(px(9.0))
                .rounded(px(10.0))
                .border_1()
                .border_color(border_color)
                .bg(bg)
                .cursor_pointer()
                .hover(move |s| if active { s } else { s.bg(hover_bg) })
                .on_click(move |_event, _window, cx| {
                    overlays_click.update(cx, |overlays, cx| {
                        overlays.set_rewind_scope(scope, cx);
                    });
                })
                .child(
                    div()
                        .mt(px(2.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(14.0))
                        .rounded_full()
                        .border_1()
                        .border_color(if active {
                            theme.accent
                        } else {
                            theme.border_strong
                        })
                        .when(active, |dot| {
                            dot.child(div().size(px(6.0)).rounded_full().bg(theme.accent))
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_primary)
                                .child(title),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .line_height(px(16.0))
                                .text_color(theme.fg_muted)
                                .child(desc),
                        ),
                ),
        );
    }

    body = body.child(scope_list);

    if selected_scope.includes_files() {
        body = body.child(
            div()
                .flex()
                .items_start()
                .gap(px(6.0))
                .pt(px(2.0))
                .child(
                    div().mt(px(1.0)).child(
                        Icon::new(IconName::Info)
                            .size(px(13.0))
                            .color(theme.fg_muted),
                    ),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(11.5))
                        .line_height(px(16.0))
                        .text_color(theme.fg_muted)
                        .child(tr!(cx, "confirm.rewind_files_bash_note")),
                ),
        );
    }

    let cancel_btn = Button::new(("confirm-rewind-turn", 10usize), tr!(cx, "common.cancel"))
        .secondary()
        .on_click(move |_event, _window, cx| {
            overlays_cancel.update(cx, |overlays, cx| {
                overlays.dismiss_confirm(cx);
            });
        });

    let confirm_btn = Button::new(
        ("confirm-rewind-turn", 11usize),
        tr!(cx, "confirm.rewind_confirm"),
    )
    .danger()
    .on_click(move |_event, window, cx| {
        run_rewind(selected_scope, window, cx);
    });

    ModalDialog::new("confirm-rewind-turn")
        .width(px(460.0))
        .open(is_open)
        .priority(OVERLAY_PRIORITY_CONFIRM)
        .title(tr!(cx, "confirm.rewind_turn_title", turn = turn))
        .body(body)
        .footer(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    div()
                        .debug_selector(|| "confirm-cancel:confirm-rewind-turn".to_string())
                        .child(cancel_btn),
                )
                .child(
                    div()
                        .debug_selector(|| "confirm-ok:confirm-rewind-turn".to_string())
                        .child(confirm_btn),
                ),
        )
        .on_close(move |_window, cx| {
            overlays_close.update(cx, |overlays, cx| {
                overlays.dismiss_confirm(cx);
            });
        })
}
