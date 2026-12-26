//! Shared shell overlay coordinator (`ShellOverlayState`): active dialog presence, confirmation
//! targets, toast queue, and settings/terminal routing requests.

use std::cell::Cell;

use gpui::{AppContext, Context, Entity, SharedString};
use nmd_base::id::{BotId, ChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_chat_ui::{ImageLightboxRequest, LightboxPayload, MermaidLightboxRequest};
use nmd_protocol::chat::{BlobRef, FileReference, RewindCapabilities, RewindScope};
use nmd_ui::{AnimatedPresence, OverlayMotion, ToastQueue, ToastTone};

use super::onboarding_dialog::OnboardingMode;
use super::settings_dialog::SettingsSection;

#[derive(Clone, Debug)]
pub(super) enum ConfirmTarget {
    DeleteChat {
        chat_id: ChatId,
        title: String,
    },
    DeleteWorkspace {
        workspace_id: WorkspaceId,
        name: String,
    },
    DeleteBot {
        bot_id: BotId,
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

#[derive(Clone, Debug)]
pub(super) enum ActiveDialog {
    AddWorkspace,
    BotForm(Option<BotId>),
    QuickSearch,
    ResumeSession {
        workspace_id: WorkspaceId,
        source_chat_id: Option<ChatId>,
    },
    ProjectHistory(WorkspaceId),
    Settings,
    Onboarding(OnboardingMode),
    ImageLightbox(LightboxPayload),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActiveDialogType {
    AddWorkspace,
    BotForm,
    QuickSearch,
    ResumeSession,
    ProjectHistory,
    Settings,
    Onboarding,
    ImageLightbox,
}

impl ActiveDialog {
    pub(super) const fn ty(&self) -> ActiveDialogType {
        match self {
            Self::AddWorkspace => ActiveDialogType::AddWorkspace,
            Self::BotForm(_) => ActiveDialogType::BotForm,
            Self::QuickSearch => ActiveDialogType::QuickSearch,
            Self::ResumeSession { .. } => ActiveDialogType::ResumeSession,
            Self::ProjectHistory(_) => ActiveDialogType::ProjectHistory,
            Self::Settings => ActiveDialogType::Settings,
            Self::Onboarding(_) => ActiveDialogType::Onboarding,
            Self::ImageLightbox(_) => ActiveDialogType::ImageLightbox,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum SettingsTarget {
    Section(SettingsSection),
    Provider(ProviderId),
    Workspace(WorkspaceId),
    Sessions(Option<WorkspaceId>),
}

/// Root-level modal, confirmation, and toast coordinator shared by shell panes.
pub(crate) struct ShellOverlayState {
    pub(super) active_dialog: AnimatedPresence<ActiveDialog>,
    active_settings_section: Cell<SettingsSection>,
    settings_request: Option<(u64, SettingsTarget)>,
    terminal_command_request: Option<(u64, TerminalControlCommand)>,
    settings_request_seq: u64,
    pub(super) confirm_delete: AnimatedPresence<ConfirmTarget>,
    confirm_dont_ask_again: bool,
    rewind_scope: RewindScope,
    pub toasts: Entity<ToastQueue>,
}

impl ShellOverlayState {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let toasts = cx.new(|_| ToastQueue::new());

        Self {
            active_dialog: AnimatedPresence::closed(),
            active_settings_section: Cell::new(SettingsSection::General),
            settings_request: None,
            terminal_command_request: None,
            settings_request_seq: 0,
            confirm_delete: AnimatedPresence::closed(),
            confirm_dont_ask_again: false,
            rewind_scope: RewindScope::ConversationOnly,
            toasts,
        }
    }

    fn current_dialog(&self) -> Option<&ActiveDialog> {
        self.active_dialog.current().map(|(dialog, _)| dialog)
    }

    fn open_dialog_kind(&self) -> Option<ActiveDialogType> {
        self.active_dialog
            .current()
            .and_then(|(dialog, is_open)| is_open.then_some(dialog.ty()))
    }

    fn is_dialog_open(&self, ty: ActiveDialogType) -> bool {
        self.open_dialog_kind() == Some(ty)
    }

    fn is_dialog_mounted(&self, ty: ActiveDialogType) -> bool {
        self.current_dialog().is_some_and(|d| d.ty() == ty)
    }

    #[cfg(test)]
    pub fn is_add_workspace_open(&self) -> bool {
        self.is_dialog_open(ActiveDialogType::AddWorkspace)
    }

    pub fn is_quick_search_open(&self) -> bool {
        self.is_dialog_open(ActiveDialogType::QuickSearch)
    }

    pub fn is_resume_session_open(&self) -> bool {
        self.is_dialog_open(ActiveDialogType::ResumeSession)
    }

    pub fn resume_session_workspace_id(&self) -> Option<&WorkspaceId> {
        match self.current_dialog() {
            Some(ActiveDialog::ResumeSession { workspace_id, .. }) => Some(workspace_id),
            _ => None,
        }
    }

    pub fn resume_session_source_chat_id(&self) -> Option<&ChatId> {
        match self.current_dialog() {
            Some(ActiveDialog::ResumeSession { source_chat_id, .. }) => source_chat_id.as_ref(),
            _ => None,
        }
    }

    pub fn is_project_history_open(&self) -> bool {
        self.is_dialog_open(ActiveDialogType::ProjectHistory)
    }

    pub fn project_history_workspace_id(&self) -> Option<&WorkspaceId> {
        match self.current_dialog() {
            Some(ActiveDialog::ProjectHistory(ws_id)) => Some(ws_id),
            _ => None,
        }
    }

    pub fn is_settings_open(&self) -> bool {
        self.is_dialog_open(ActiveDialogType::Settings)
    }

    pub fn is_onboarding_open(&self) -> bool {
        self.is_dialog_open(ActiveDialogType::Onboarding)
    }

    pub fn onboarding_mode(&self) -> Option<OnboardingMode> {
        match self.current_dialog() {
            Some(ActiveDialog::Onboarding(mode)) => Some(*mode),
            _ => None,
        }
    }

    fn is_first_launch_onboarding_open(&self) -> bool {
        self.is_onboarding_open() && self.onboarding_mode() == Some(OnboardingMode::FirstLaunch)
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

    pub(super) fn settings_request(&self) -> Option<&(u64, SettingsTarget)> {
        self.settings_request.as_ref()
    }

    pub fn terminal_command_request(&self) -> Option<(u64, &TerminalControlCommand)> {
        self.terminal_command_request
            .as_ref()
            .map(|(seq, cmd)| (*seq, cmd))
    }

    fn next_request_seq(&mut self) -> u64 {
        self.settings_request_seq = self.settings_request_seq.wrapping_add(1);
        self.settings_request_seq
    }

    fn open_dialog(
        &mut self,
        dialog: ActiveDialog,
        respect_onboarding: bool,
        cx: &mut Context<Self>,
    ) {
        if respect_onboarding && self.is_first_launch_onboarding_open() {
            return;
        }
        self.confirm_delete.close_immediately(cx);
        self.active_dialog.open(dialog, cx);
    }

    fn open_settings_target(&mut self, target: SettingsTarget, cx: &mut Context<Self>) {
        if self.is_first_launch_onboarding_open() {
            return;
        }
        self.settings_request = Some((self.next_request_seq(), target));
        self.open_dialog(ActiveDialog::Settings, false, cx);
    }

    pub(crate) fn open_settings_section(
        &mut self,
        section: SettingsSection,
        cx: &mut Context<Self>,
    ) {
        self.open_settings_target(SettingsTarget::Section(section), cx);
    }

    pub fn open_terminal_settings(&mut self, cx: &mut Context<Self>) {
        self.open_settings_section(SettingsSection::Terminal, cx);
    }

    pub fn open_usage_settings(&mut self, cx: &mut Context<Self>) {
        self.open_settings_section(SettingsSection::Usage, cx);
    }

    pub fn open_token_stats_settings(&mut self, cx: &mut Context<Self>) {
        self.open_settings_section(SettingsSection::TokenStats, cx);
    }

    fn request_terminal_command(&mut self, cmd: TerminalControlCommand, cx: &mut Context<Self>) {
        let seq = self.next_request_seq();
        self.terminal_command_request = Some((seq, cmd));
        cx.notify();
    }

    pub fn request_terminal_clear(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        self.request_terminal_command(TerminalControlCommand::Clear(terminal_id), cx);
    }

    pub fn request_terminal_restart(&mut self, terminal_id: TerminalId, cx: &mut Context<Self>) {
        self.request_terminal_command(TerminalControlCommand::Restart(terminal_id), cx);
    }

    #[cfg(test)]
    pub fn is_image_lightbox_open(&self) -> bool {
        self.is_dialog_open(ActiveDialogType::ImageLightbox)
    }

    pub fn has_blocking_modal(&self) -> bool {
        self.active_dialog.is_open() || self.confirm_delete.is_open()
    }

    pub fn is_image_lightbox_mounted(&self) -> bool {
        self.is_dialog_mounted(ActiveDialogType::ImageLightbox)
    }

    #[cfg(test)]
    pub fn is_quick_search_mounted(&self) -> bool {
        self.is_dialog_mounted(ActiveDialogType::QuickSearch)
    }

    #[cfg(test)]
    pub fn is_settings_mounted(&self) -> bool {
        self.is_dialog_mounted(ActiveDialogType::Settings)
    }

    pub fn open_add_workspace(&mut self, cx: &mut Context<Self>) {
        self.open_dialog(ActiveDialog::AddWorkspace, true, cx);
    }

    pub fn open_create_bot(&mut self, cx: &mut Context<Self>) {
        self.open_dialog(ActiveDialog::BotForm(None), true, cx);
    }

    pub fn open_edit_bot(&mut self, bot_id: BotId, cx: &mut Context<Self>) {
        self.open_dialog(ActiveDialog::BotForm(Some(bot_id)), true, cx);
    }

    pub fn open_quick_search(&mut self, cx: &mut Context<Self>) {
        self.open_dialog(ActiveDialog::QuickSearch, true, cx);
    }

    pub fn open_resume_session(
        &mut self,
        workspace_id: WorkspaceId,
        source_chat_id: Option<ChatId>,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            ActiveDialog::ResumeSession {
                workspace_id,
                source_chat_id,
            },
            true,
            cx,
        );
    }

    pub fn open_project_history(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        self.open_dialog(ActiveDialog::ProjectHistory(workspace_id), true, cx);
    }

    pub(crate) fn set_active_settings_section(&self, section: SettingsSection) {
        self.active_settings_section.set(section);
    }

    pub(crate) fn is_settings_section_active(&self, section: SettingsSection) -> bool {
        self.is_settings_open() && self.active_settings_section.get() == section
    }

    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.settings_request = None;
        self.open_dialog(ActiveDialog::Settings, true, cx);
    }

    pub fn open_onboarding(&mut self, mode: OnboardingMode, cx: &mut Context<Self>) {
        self.open_dialog(ActiveDialog::Onboarding(mode), false, cx);
    }

    pub fn dismiss_onboarding(&mut self, cx: &mut Context<Self>) {
        if self.is_dialog_mounted(ActiveDialogType::Onboarding) {
            self.active_dialog.close(
                OverlayMotion::DIALOG_EXIT_DURATION,
                |state| &mut state.active_dialog,
                cx,
            );
        }
    }

    pub fn open_provider_settings(&mut self, provider_id: ProviderId, cx: &mut Context<Self>) {
        self.open_settings_target(SettingsTarget::Provider(provider_id), cx);
    }

    pub fn open_workspace_settings(&mut self, workspace_id: WorkspaceId, cx: &mut Context<Self>) {
        self.open_settings_target(SettingsTarget::Workspace(workspace_id), cx);
    }

    pub fn open_external_sessions_settings(
        &mut self,
        workspace_id: Option<WorkspaceId>,
        cx: &mut Context<Self>,
    ) {
        self.open_settings_target(SettingsTarget::Sessions(workspace_id), cx);
    }

    pub fn open_image_lightbox(&mut self, request: ImageLightboxRequest, cx: &mut Context<Self>) {
        self.open_dialog(
            ActiveDialog::ImageLightbox(LightboxPayload::Images(request)),
            false,
            cx,
        );
    }

    pub fn open_mermaid_lightbox(
        &mut self,
        request: MermaidLightboxRequest,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            ActiveDialog::ImageLightbox(LightboxPayload::Mermaid(request)),
            false,
            cx,
        );
    }

    pub fn close_non_onboarding_modals(&mut self, cx: &mut Context<Self>) {
        if !self.is_dialog_mounted(ActiveDialogType::Onboarding) {
            self.active_dialog.close_immediately(cx);
        }
        self.confirm_delete.close_immediately(cx);
    }

    pub fn dismiss_image_lightbox(&mut self, cx: &mut Context<Self>) {
        if self.is_dialog_mounted(ActiveDialogType::ImageLightbox) {
            self.active_dialog.close(
                OverlayMotion::DIALOG_EXIT_DURATION,
                |state| &mut state.active_dialog,
                cx,
            );
        }
    }

    fn open_confirm(
        &mut self,
        target: ConfirmTarget,
        close_settings_and_lightbox: bool,
        cx: &mut Context<Self>,
    ) {
        let should_close_dialog = match self.current_dialog().map(ActiveDialog::ty) {
            Some(
                ActiveDialogType::AddWorkspace
                | ActiveDialogType::BotForm
                | ActiveDialogType::QuickSearch,
            ) => true,
            Some(ActiveDialogType::Settings | ActiveDialogType::ImageLightbox) => {
                close_settings_and_lightbox
            }
            _ => false,
        };

        if should_close_dialog {
            self.active_dialog.close_immediately(cx);
        }

        self.confirm_dont_ask_again = false;
        self.confirm_delete.open(target, cx);
    }

    pub fn confirm_delete_chat(&mut self, chat_id: ChatId, title: String, cx: &mut Context<Self>) {
        self.open_confirm(ConfirmTarget::DeleteChat { chat_id, title }, false, cx);
    }

    pub fn confirm_delete_workspace(
        &mut self,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::DeleteWorkspace { workspace_id, name },
            false,
            cx,
        );
    }

    pub fn confirm_delete_bot(&mut self, bot_id: BotId, name: String, cx: &mut Context<Self>) {
        self.open_confirm(ConfirmTarget::DeleteBot { bot_id, name }, false, cx);
    }

    pub fn confirm_hibernate_chat(
        &mut self,
        chat_id: ChatId,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(ConfirmTarget::HibernateChat { chat_id, title }, false, cx);
    }

    pub fn confirm_archive_chat(&mut self, chat_id: ChatId, title: String, cx: &mut Context<Self>) {
        self.open_confirm(ConfirmTarget::ArchiveChat { chat_id, title }, false, cx);
    }

    pub fn confirm_close_chat(
        &mut self,
        chat_id: ChatId,
        title: String,
        is_busy: bool,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::CloseChat {
                chat_id,
                title,
                is_busy,
            },
            false,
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
        self.open_confirm(
            ConfirmTarget::CloseTerminal {
                terminal_id,
                title,
                is_busy,
            },
            false,
            cx,
        );
    }

    pub fn confirm_hibernate_terminal(
        &mut self,
        terminal_id: TerminalId,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::HibernateTerminal { terminal_id, title },
            false,
            cx,
        );
    }

    pub fn confirm_hibernate_workspace_chats(
        &mut self,
        workspace_id: WorkspaceId,
        name: String,
        busy_count: usize,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::HibernateWorkspaceChats {
                workspace_id,
                name,
                busy_count,
            },
            false,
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
        self.open_confirm(
            ConfirmTarget::CloseWorkspaceTabs {
                workspace_id,
                name,
                tab_count,
                busy_count,
            },
            false,
            cx,
        );
    }

    pub fn confirm_close_window(
        &mut self,
        busy_count: usize,
        quit_app: bool,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::CloseWindow {
                busy_count,
                quit_app,
            },
            false,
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
        self.open_confirm(
            ConfirmTarget::ForkTurn {
                chat_id,
                turn,
                preview,
                is_latest_turn,
            },
            true,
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
        self.rewind_scope = capabilities
            .default_scope()
            .unwrap_or(RewindScope::ConversationOnly);

        self.open_confirm(
            ConfirmTarget::RewindTurn {
                chat_id,
                turn,
                preview,
                capabilities,
            },
            true,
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
        self.open_confirm(
            ConfirmTarget::CacheExpiredSend {
                chat_id,
                text,
                attachments,
                references,
                steer,
                elapsed_ms,
                ttl_minutes,
            },
            true,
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
        if !self.is_first_launch_onboarding_open() {
            self.active_dialog.close(
                OverlayMotion::DIALOG_EXIT_DURATION,
                |state| &mut state.active_dialog,
                cx,
            );
        }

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
