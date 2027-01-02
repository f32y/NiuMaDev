//! Shared shell overlay coordinator (`ShellOverlayState`): active dialog presence, confirmation
//! targets, toast queue, and settings/terminal routing requests.

use std::cell::Cell;

use gpui::{App, AppContext, AsyncApp, Context, Entity, SharedString, WeakEntity};
use nmd_app_core::{ConfirmKind, ConfirmSpec, ConfirmToneSpec, LifecycleEffect, TabCloseEffect};
use nmd_base::id::{BotId, ChatId, DeviceId, ProviderId, TerminalId, WorkspaceId};
use nmd_chat_ui::{
    ImageActionNotice, ImageLightboxRequest, LightboxPayload, MermaidLightboxRequest,
};
use nmd_i18n::tr;
use nmd_protocol::bot::BotAutomationRecord;
use nmd_protocol::chat::RewindScope;
use nmd_ui::{AnimatedPresence, OverlayMotion, ToastQueue, ToastTone};

use crate::views::onboarding_dialog::OnboardingMode;
use crate::views::settings_dialog::SettingsSection;

#[derive(Clone, Debug)]
pub(super) enum ConfirmTarget {
    TabClose(ConfirmSpec<TabCloseEffect>),
    Lifecycle(ConfirmSpec<LifecycleEffect>),
    RemoteDeleteChat {
        host_id: DeviceId,
        chat_id: ChatId,
        title: String,
    },
    RemoteDeleteWorkspace {
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        name: String,
    },
    RemoteDeleteBot {
        host_id: DeviceId,
        bot_id: BotId,
        name: String,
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
    BotForm {
        host_id: Option<DeviceId>,
        bot_id: Option<BotId>,
    },
    BotAutomationForm {
        host_id: Option<DeviceId>,
        bot_id: BotId,
        automation: Option<Box<BotAutomationRecord>>,
    },
    QuickSearch,
    ResumeSession {
        workspace_id: WorkspaceId,
        source_chat_id: Option<ChatId>,
    },
    ProjectHistory {
        workspace_id: WorkspaceId,
        host_id: Option<DeviceId>,
    },
    Settings,
    Onboarding(OnboardingMode),
    ImageLightbox(LightboxPayload),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ActiveDialogType {
    AddWorkspace,
    BotForm,
    BotAutomationForm,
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
            Self::BotForm { .. } => ActiveDialogType::BotForm,
            Self::BotAutomationForm { .. } => ActiveDialogType::BotAutomationForm,
            Self::QuickSearch => ActiveDialogType::QuickSearch,
            Self::ResumeSession { .. } => ActiveDialogType::ResumeSession,
            Self::ProjectHistory { .. } => ActiveDialogType::ProjectHistory,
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
    settings_request_seq: u64,
    pub(super) confirm_delete: AnimatedPresence<ConfirmTarget>,
    confirm_checkbox_checked: bool,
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
            settings_request_seq: 0,
            confirm_delete: AnimatedPresence::closed(),
            confirm_checkbox_checked: false,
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

    pub fn project_history_target(&self) -> Option<(&WorkspaceId, Option<&DeviceId>)> {
        match self.current_dialog() {
            Some(ActiveDialog::ProjectHistory {
                workspace_id,
                host_id,
            }) => Some((workspace_id, host_id.as_ref())),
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

    pub fn confirm_checkbox_checked(&self) -> bool {
        self.confirm_checkbox_checked
    }

    pub fn set_confirm_checkbox_checked(&mut self, checked: bool, cx: &mut Context<Self>) {
        if self.confirm_checkbox_checked != checked {
            self.confirm_checkbox_checked = checked;
            cx.notify();
        }
    }

    pub(super) fn settings_request(&self) -> Option<&(u64, SettingsTarget)> {
        self.settings_request.as_ref()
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

    pub fn open_add_workspace(&mut self, cx: &mut Context<Self>) {
        self.open_dialog(ActiveDialog::AddWorkspace, true, cx);
    }

    pub fn open_create_bot(&mut self, cx: &mut Context<Self>) {
        self.open_dialog(
            ActiveDialog::BotForm {
                host_id: None,
                bot_id: None,
            },
            true,
            cx,
        );
    }

    pub fn open_edit_bot(&mut self, bot_id: BotId, cx: &mut Context<Self>) {
        self.open_dialog(
            ActiveDialog::BotForm {
                host_id: None,
                bot_id: Some(bot_id),
            },
            true,
            cx,
        );
    }

    pub fn open_edit_remote_bot(
        &mut self,
        host_id: DeviceId,
        bot_id: BotId,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            ActiveDialog::BotForm {
                host_id: Some(host_id),
                bot_id: Some(bot_id),
            },
            true,
            cx,
        );
    }

    pub fn open_create_bot_automation(&mut self, bot_id: BotId, cx: &mut Context<Self>) {
        self.open_dialog(
            ActiveDialog::BotAutomationForm {
                host_id: None,
                bot_id,
                automation: None,
            },
            true,
            cx,
        );
    }

    pub fn open_create_remote_bot_automation(
        &mut self,
        host_id: DeviceId,
        bot_id: BotId,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            ActiveDialog::BotAutomationForm {
                host_id: Some(host_id),
                bot_id,
                automation: None,
            },
            true,
            cx,
        );
    }

    pub fn open_edit_bot_automation(
        &mut self,
        bot_id: BotId,
        automation: BotAutomationRecord,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            ActiveDialog::BotAutomationForm {
                host_id: None,
                bot_id,
                automation: Some(Box::new(automation)),
            },
            true,
            cx,
        );
    }

    pub fn open_edit_remote_bot_automation(
        &mut self,
        host_id: DeviceId,
        bot_id: BotId,
        automation: BotAutomationRecord,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            ActiveDialog::BotAutomationForm {
                host_id: Some(host_id),
                bot_id,
                automation: Some(Box::new(automation)),
            },
            true,
            cx,
        );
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
        self.open_dialog(
            ActiveDialog::ProjectHistory {
                workspace_id,
                host_id: None,
            },
            true,
            cx,
        );
    }

    pub fn open_remote_project_history(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        cx: &mut Context<Self>,
    ) {
        self.open_dialog(
            ActiveDialog::ProjectHistory {
                workspace_id,
                host_id: Some(host_id),
            },
            true,
            cx,
        );
    }

    pub fn open_remote_delete_chat_confirm(
        &mut self,
        host_id: DeviceId,
        chat_id: ChatId,
        title: String,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::RemoteDeleteChat {
                host_id,
                chat_id,
                title,
            },
            false,
            cx,
        );
    }

    pub fn open_remote_delete_workspace_confirm(
        &mut self,
        host_id: DeviceId,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::RemoteDeleteWorkspace {
                host_id,
                workspace_id,
                name,
            },
            false,
            cx,
        );
    }

    pub fn open_remote_delete_bot_confirm(
        &mut self,
        host_id: DeviceId,
        bot_id: BotId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(
            ConfirmTarget::RemoteDeleteBot {
                host_id,
                bot_id,
                name,
            },
            false,
            cx,
        );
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

    #[cfg(not(test))]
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
                | ActiveDialogType::BotAutomationForm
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

        self.confirm_checkbox_checked = false;
        self.confirm_delete.open(target, cx);
    }

    pub(super) fn confirm_tab_close_spec(
        &mut self,
        spec: ConfirmSpec<TabCloseEffect>,
        cx: &mut Context<Self>,
    ) {
        self.open_confirm(ConfirmTarget::TabClose(spec), false, cx);
    }

    pub(super) fn confirm_lifecycle_spec(
        &mut self,
        spec: ConfirmSpec<LifecycleEffect>,
        cx: &mut Context<Self>,
    ) {
        if let ConfirmKind::RewindTurn { capabilities, .. } = &spec.kind {
            self.rewind_scope = capabilities
                .default_scope()
                .unwrap_or(RewindScope::ConversationOnly);
        }

        let close_settings_and_lightbox = spec.kind.closes_settings_and_lightbox();

        self.open_confirm(
            ConfirmTarget::Lifecycle(spec),
            close_settings_and_lightbox,
            cx,
        );
    }

    pub fn confirm_delete_chat(&mut self, chat_id: ChatId, title: String, cx: &mut Context<Self>) {
        self.confirm_lifecycle_spec(
            ConfirmSpec {
                kind: ConfirmKind::DeleteChat {
                    title,
                    is_busy: false,
                    has_busy_drawer: false,
                },
                tone: ConfirmToneSpec::Danger,
                allow_dont_ask_again: false,
                effect: LifecycleEffect::DeleteChat { chat_id },
            },
            cx,
        );
    }

    pub fn confirm_delete_workspace(
        &mut self,
        workspace_id: WorkspaceId,
        name: String,
        cx: &mut Context<Self>,
    ) {
        self.confirm_lifecycle_spec(
            ConfirmSpec {
                kind: ConfirmKind::DeleteWorkspace { name },
                tone: ConfirmToneSpec::Danger,
                allow_dont_ask_again: false,
                effect: LifecycleEffect::DeleteWorkspace {
                    workspace_id,
                    delete_data: true,
                },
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
            Some((
                ConfirmTarget::Lifecycle(ConfirmSpec {
                    effect: LifecycleEffect::SubmitCacheExpiredPrompt { chat_id, .. },
                    ..
                }),
                _,
            )) if active_chat_id != Some(chat_id)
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
        self.confirm_checkbox_checked = false;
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

/// Ergonomic toast dispatch helpers on `Entity<ShellOverlayState>` and `WeakEntity<ShellOverlayState>`.
pub(crate) trait OverlayToastExt {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    );

    fn toast_ok(&self, title: impl Into<SharedString>, detail: Option<SharedString>, cx: &mut App) {
        self.toast(ToastTone::Success, title, detail, cx);
    }

    fn toast_info(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Info, title, detail, cx);
    }

    fn toast_warn(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Warning, title, detail, cx);
    }

    fn toast_err(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        self.toast(ToastTone::Error, title, detail, cx);
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    );

    fn toast_err_async(
        &self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        self.toast_async(ToastTone::Error, title, detail, cx);
    }

    fn toast_image_action(&self, notice: &ImageActionNotice, cx: &mut App) {
        match notice {
            ImageActionNotice::Copied => {
                let title = tr!(cx, "lightbox.image_copied");
                self.toast_ok(title, None, cx);
            }
            ImageActionNotice::CopyFailed(err) => {
                let title = tr!(cx, "lightbox.image_copy_failed");
                self.toast_err(title, Some(err.clone()), cx);
            }
            ImageActionNotice::Saved(filename) => {
                let title = tr!(cx, "lightbox.image_saved", filename = filename.as_ref());
                self.toast_ok(title, None, cx);
            }
            ImageActionNotice::SaveFailed(err) => {
                let title = tr!(cx, "lightbox.image_save_failed");
                self.toast_err(title, Some(err.clone()), cx);
            }
        }
    }
}

impl OverlayToastExt for Entity<ShellOverlayState> {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        let title = title.into();
        self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        let title = title.into();
        self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }
}

impl OverlayToastExt for WeakEntity<ShellOverlayState> {
    fn toast(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut App,
    ) {
        let title = title.into();
        let _ = self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }

    fn toast_async(
        &self,
        tone: ToastTone,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut AsyncApp,
    ) {
        let title = title.into();
        let _ = self.update(cx, |overlays, cx| {
            overlays.push_toast(tone, title, detail, cx);
        });
    }
}
