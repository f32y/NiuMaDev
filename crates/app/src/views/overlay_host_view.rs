//! Independent GPUI sub-view that hosts all root overlays (modal dialogs, confirmation prompts,
//! update notification card, and toast viewport).
//!
//! Isolating overlay, toast, and updater observations inside this entity prevents toasts, confirm
//! checkbox toggles, modal transitions, and updater download ticks from triggering root
//! `MainView::render()`. Modal dialog entities are instantiated lazily on first open so cold
//! startup allocates zero dialog state.

use std::time::Instant;

use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, IntoElement,
    ParentElement, Render, Styled, Subscription, Window, div, px,
};
use nmd_base::id::DeviceId;
use nmd_chat_ui::{ImageActionNotice, ImageLightboxEvent, ImageLightboxView};
use nmd_i18n::tr;
use nmd_remote_core::format_grouped_device_id;
use nmd_ui::{
    ActiveTheme, AnimatedPresence, ConfirmDialog, ConfirmTone, OverlayHost, OverlayLayer,
    OverlayMotion, StyledExt, ToastViewport, text_el, v_stack,
};

use crate::app_state::AppState;
use crate::update::UpdaterController;
use crate::views::add_workspace_dialog::AddWorkspaceDialog;
use crate::views::app_actions::open_target;
use crate::views::bot_create_dialog::BotFormDialog;
use crate::views::bot_panel::automation_dialog::BotAutomationFormDialog;
use crate::views::onboarding_dialog::OnboardingDialog;
use crate::views::quick_search_dialog::QuickSearchDialog;
use crate::views::settings_dialog::SettingsDialog;
use crate::views::shell_overlays::{
    ActiveDialog, ActiveDialogType, OverlayToastExt, ShellOverlayState,
};
use crate::views::update_card::render_update_notification_card;
use crate::views::view_helpers::{observe_theme_locale, remote_platform_label};
use crate::views::workspace_history_dialog::{HistoryDialogMode, WorkspaceHistoryDialog};
use crate::views::workspace_view::WorkspaceView;
use crate::window::TITLEBAR_HEIGHT;

#[derive(Clone, Copy, Debug)]
pub(crate) enum OverlayHostEvent {
    AllModalsClosed,
    ConfirmedWindowClose { quit_app: bool },
}

pub(crate) struct ShellOverlayHostInit {
    pub started_at: Instant,
    pub store: Entity<AppState>,
    pub overlays: Entity<ShellOverlayState>,
    pub updater: Entity<UpdaterController>,
    pub workspace_view: Entity<WorkspaceView>,
}

pub(crate) struct ShellOverlayHostView {
    pub(super) confirm_focus_handle: FocusHandle,
    started_at: Instant,
    pub(super) store: Entity<AppState>,
    pub(super) overlays: Entity<ShellOverlayState>,
    pub(super) updater: Entity<UpdaterController>,
    pub(super) workspace_view: Entity<WorkspaceView>,
    quick_search: Option<Entity<QuickSearchDialog>>,
    resume_session: Option<Entity<WorkspaceHistoryDialog>>,
    project_history: Option<Entity<WorkspaceHistoryDialog>>,
    settings_dialog: Option<Entity<SettingsDialog>>,
    onboarding_dialog: Option<Entity<OnboardingDialog>>,
    image_lightbox: Option<Entity<ImageLightboxView>>,
    image_lightbox_sub: Option<Subscription>,
    add_workspace: Option<Entity<AddWorkspaceDialog>>,
    bot_form: Option<Entity<BotFormDialog>>,
    bot_automation_form: Option<Entity<BotAutomationFormDialog>>,
    last_busy_chat_count: usize,
    update_card_presence: AnimatedPresence<()>,
    last_open_dialog: Option<ActiveDialogType>,
    image_lightbox_was_mounted: bool,
    confirm_was_open: bool,
    last_pending_pairing: Option<(DeviceId, String)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OverlayHostEvent> for ShellOverlayHostView {}

impl ShellOverlayHostView {
    pub(crate) fn new(
        init: ShellOverlayHostInit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let ShellOverlayHostInit {
            started_at,
            store,
            overlays,
            updater,
            workspace_view,
        } = init;

        let last_busy_chat_count = store.read(cx).busy_chat_count();
        let initial_updater_card_shown = updater.read(cx).should_show_floating_card();
        let mut last_feed_revision = store.read(cx).feed_revision();

        let store_sub = cx.observe(&store, move |this, store, cx| {
            let store_ref = store.read(cx);
            let feed_rev = store_ref.feed_revision();

            if feed_rev == last_feed_revision {
                return;
            }

            last_feed_revision = feed_rev;
            let busy_count = store_ref.busy_chat_count();

            if this.last_busy_chat_count != busy_count {
                this.last_busy_chat_count = busy_count;
                if this.update_card_presence.is_open() {
                    cx.notify();
                }
            }
        });

        let updater_sub = cx.observe(&updater, |this, updater, cx| {
            let shown = updater.read(cx).should_show_floating_card();

            if shown && !this.update_card_presence.is_open() {
                this.update_card_presence.open((), cx);
            } else if !shown && this.update_card_presence.is_open() {
                this.update_card_presence.close(
                    OverlayMotion::TOAST_EXIT_DURATION,
                    |this| &mut this.update_card_presence,
                    cx,
                );
            } else if shown {
                cx.notify();
            }
        });

        let overlay_sub = cx.observe_in(&overlays, window, |this, overlays, window, cx| {
            let (open_dialog, lightbox_mounted, confirm_open) = {
                let state = overlays.read(cx);
                let open_dialog = state
                    .active_dialog
                    .current()
                    .and_then(|(dialog, open)| open.then(|| dialog.clone()));

                (
                    open_dialog,
                    state.is_image_lightbox_mounted(),
                    state.is_confirm_open(),
                )
            };

            let open_kind = open_dialog.as_ref().map(ActiveDialog::ty);

            if open_kind != this.last_open_dialog {
                match this.last_open_dialog {
                    Some(ActiveDialogType::ImageLightbox) => {
                        if let Some(lb) = &this.image_lightbox {
                            lb.update(cx, |lightbox, cx| lightbox.set_open(false, cx));
                        }
                    }
                    Some(ActiveDialogType::AddWorkspace) => {
                        if let Some(dialog) = &this.add_workspace {
                            dialog.update(cx, |dialog, cx| dialog.set_open(false, cx));
                        }
                    }
                    Some(ActiveDialogType::BotForm) => {
                        if let Some(dialog) = &this.bot_form {
                            dialog.update(cx, |dialog, cx| dialog.set_open(false, cx));
                        }
                    }
                    Some(ActiveDialogType::BotAutomationForm) => {
                        if let Some(dialog) = &this.bot_automation_form {
                            dialog.update(cx, |dialog, cx| dialog.set_open(false, cx));
                        }
                    }
                    _ => {}
                }

                if let Some(dialog) = open_dialog {
                    this.activate_dialog(dialog, window, cx);
                }
            }

            if confirm_open && !this.confirm_was_open {
                window.focus(&this.confirm_focus_handle, cx);
            }

            if !lightbox_mounted
                && this.image_lightbox_was_mounted
                && let Some(lb) = &this.image_lightbox
            {
                lb.update(cx, |lightbox, cx| lightbox.release_resources(cx));
            }

            let any_was_open = this.last_open_dialog.is_some() || this.confirm_was_open;
            let any_is_open = open_kind.is_some() || confirm_open;

            if any_was_open && !any_is_open {
                cx.emit(OverlayHostEvent::AllModalsClosed);
            }

            this.last_open_dialog = open_kind;
            this.image_lightbox_was_mounted = lightbox_mounted;
            this.confirm_was_open = confirm_open;
            cx.notify();
        });

        let toast_queue = overlays.read(cx).toasts.clone();
        let toast_sub = cx.observe(&toast_queue, |_this, _toasts, cx| cx.notify());
        let remote_peers_store = store.read(cx).remote_peers_store().clone();
        let initial_pending_pairing = remote_peers_store
            .read(cx)
            .pending_approval()
            .map(|req| (req.device_id.clone(), req.sas_code.clone()));

        let remote_peers_sub = cx.observe(&remote_peers_store, |this, rp, cx| {
            let next_pending = rp
                .read(cx)
                .pending_approval()
                .map(|req| (req.device_id.clone(), req.sas_code.clone()));

            if this.last_pending_pairing != next_pending {
                this.last_pending_pairing = next_pending;
                cx.notify();
            }
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);

        let (initial_dialog, initial_lightbox_mounted, initial_confirm_open) = {
            let state = overlays.read(cx);

            (
                state
                    .active_dialog
                    .current()
                    .and_then(|(dialog, open)| open.then(|| dialog.clone())),
                state.is_image_lightbox_mounted(),
                state.is_confirm_open(),
            )
        };

        let mut host = Self {
            confirm_focus_handle: cx.focus_handle(),
            started_at,
            store,
            overlays,
            updater,
            workspace_view,
            quick_search: None,
            resume_session: None,
            project_history: None,
            settings_dialog: None,
            onboarding_dialog: None,
            image_lightbox: None,
            image_lightbox_sub: None,
            add_workspace: None,
            bot_form: None,
            bot_automation_form: None,
            last_busy_chat_count,
            update_card_presence: if initial_updater_card_shown {
                AnimatedPresence::opened(())
            } else {
                AnimatedPresence::closed()
            },
            last_open_dialog: initial_dialog.as_ref().map(ActiveDialog::ty),
            image_lightbox_was_mounted: initial_lightbox_mounted,
            confirm_was_open: initial_confirm_open,
            last_pending_pairing: initial_pending_pairing,
            _subscriptions: vec![
                store_sub,
                updater_sub,
                overlay_sub,
                toast_sub,
                remote_peers_sub,
                theme_sub,
                locale_sub,
            ],
        };

        if let Some(dialog) = initial_dialog {
            host.activate_dialog(dialog, window, cx);
        }

        host
    }

    pub(crate) fn ensure_quick_search(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<QuickSearchDialog> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.quick_search
            .get_or_insert_with(|| cx.new(|cx| QuickSearchDialog::new(store, overlays, cx)))
            .clone()
    }

    pub(crate) fn ensure_resume_session(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<WorkspaceHistoryDialog> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();

        self.resume_session
            .get_or_insert_with(|| {
                cx.new(|cx| {
                    WorkspaceHistoryDialog::new(
                        HistoryDialogMode::ResumeSession,
                        store,
                        overlays,
                        cx,
                    )
                })
            })
            .clone()
    }

    pub(crate) fn ensure_project_history(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<WorkspaceHistoryDialog> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();

        self.project_history
            .get_or_insert_with(|| {
                cx.new(|cx| {
                    WorkspaceHistoryDialog::new(
                        HistoryDialogMode::ProjectHistory,
                        store,
                        overlays,
                        cx,
                    )
                })
            })
            .clone()
    }

    pub(crate) fn ensure_settings_dialog(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<SettingsDialog> {
        let started_at = self.started_at;
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        let updater = self.updater.clone();
        let workspace = self.workspace_view.downgrade();

        self.settings_dialog
            .get_or_insert_with(|| {
                cx.new(|cx| {
                    SettingsDialog::new(started_at, store, overlays, updater, workspace, cx)
                })
            })
            .clone()
    }

    pub(crate) fn ensure_onboarding_dialog(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<OnboardingDialog> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.onboarding_dialog
            .get_or_insert_with(|| cx.new(|cx| OnboardingDialog::new(store, overlays, cx)))
            .clone()
    }

    pub(crate) fn ensure_image_lightbox(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<ImageLightboxView> {
        if let Some(lb) = &self.image_lightbox {
            return lb.clone();
        }

        let loader = self.store.read(cx).runtime().image_byte_loader(cx);
        let lightbox = cx.new(|cx| ImageLightboxView::new(Some(loader), cx));

        self.image_lightbox_sub =
            Some(cx.subscribe(&lightbox, |this, _lb, event, cx| match event {
                ImageLightboxEvent::Close => {
                    this.overlays
                        .update(cx, |overlays, cx| overlays.dismiss_image_lightbox(cx));
                }
                ImageLightboxEvent::CopySuccess => {
                    this.overlays
                        .toast_image_action(&ImageActionNotice::Copied, cx);
                }
                ImageLightboxEvent::SourceCopied => {
                    let title = tr!(cx, "lightbox.source_copied");
                    this.overlays.toast_ok(title, None, cx);
                }
                ImageLightboxEvent::CopyFailed(err) => {
                    this.overlays
                        .toast_image_action(&ImageActionNotice::CopyFailed(err.clone()), cx);
                }
                ImageLightboxEvent::SaveSuccess(filename) => {
                    this.overlays
                        .toast_image_action(&ImageActionNotice::Saved(filename.clone()), cx);
                }
                ImageLightboxEvent::SaveFailed(err) => {
                    this.overlays
                        .toast_image_action(&ImageActionNotice::SaveFailed(err.clone()), cx);
                }
                ImageLightboxEvent::OpenFile(path) => {
                    open_target(&path.to_string_lossy(), false, None, None, cx);
                }
                ImageLightboxEvent::RevealFile(path) => {
                    open_target(&path.to_string_lossy(), true, None, None, cx);
                }
            }));

        self.image_lightbox = Some(lightbox.clone());

        lightbox
    }

    fn ensure_add_workspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<AddWorkspaceDialog> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();

        self.add_workspace
            .get_or_insert_with(|| {
                cx.new(|cx| AddWorkspaceDialog::new(store, overlays, window, cx))
            })
            .clone()
    }

    fn ensure_bot_form(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<BotFormDialog> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.bot_form
            .get_or_insert_with(|| cx.new(|cx| BotFormDialog::new(store, overlays, window, cx)))
            .clone()
    }

    fn ensure_bot_automation_form(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Entity<BotAutomationFormDialog> {
        let store = self.store.clone();
        let overlays = self.overlays.clone();
        self.bot_automation_form
            .get_or_insert_with(|| cx.new(|cx| BotAutomationFormDialog::new(store, overlays, cx)))
            .clone()
    }

    fn activate_dialog(
        &mut self,
        dialog: ActiveDialog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match dialog {
            ActiveDialog::AddWorkspace => {
                let d = self.ensure_add_workspace(window, cx);
                d.update(cx, |d, cx| d.focus_on_open(window, cx));
            }
            ActiveDialog::BotForm(bot_id) => {
                if !self.store.read(cx).bots_enabled() {
                    self.overlays.update(cx, |o, cx| o.dismiss_dialogs(cx));
                    return;
                }
                let d = self.ensure_bot_form(window, cx);
                d.update(cx, |d, cx| d.open_for_bot(bot_id, window, cx));
            }
            ActiveDialog::BotAutomationForm { bot_id, automation } => {
                if !self.store.read(cx).bots_enabled() {
                    self.overlays.update(cx, |o, cx| o.dismiss_dialogs(cx));
                    return;
                }

                let d = self.ensure_bot_automation_form(cx);
                d.update(cx, |d, cx| {
                    d.open_for_automation(bot_id, automation.map(|a| *a), window, cx);
                });
            }
            ActiveDialog::QuickSearch => {
                let d = self.ensure_quick_search(cx);
                d.update(cx, |d, cx| d.reset_and_focus(window, cx));
            }
            ActiveDialog::ResumeSession {
                workspace_id,
                source_chat_id,
            } => {
                let d = self.ensure_resume_session(cx);
                d.update(cx, |d, cx| {
                    d.open_and_focus(workspace_id, source_chat_id, window, cx);
                });
            }
            ActiveDialog::ProjectHistory(ws_id) => {
                let d = self.ensure_project_history(cx);
                d.update(cx, |d, cx| d.open_and_focus(ws_id, None, window, cx));
            }
            ActiveDialog::Settings => {
                let d = self.ensure_settings_dialog(cx);
                d.update(cx, |d, cx| d.focus_on_open(window, cx));
            }
            ActiveDialog::Onboarding(mode) => {
                let d = self.ensure_onboarding_dialog(cx);
                d.update(cx, |d, cx| d.open_and_focus(mode, window, cx));
            }
            ActiveDialog::ImageLightbox(payload) => {
                let lb = self.ensure_image_lightbox(cx);
                lb.update(cx, |lb, cx| lb.open_payload(payload, cx));
                let handle = lb.focus_handle(cx);
                window.focus(&handle, cx);
            }
        }
    }

    pub(super) fn emit_confirmed_window_close(&mut self, quit_app: bool, cx: &mut Context<Self>) {
        cx.emit(OverlayHostEvent::ConfirmedWindowClose { quit_app });
    }
}

impl Render for ShellOverlayHostView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let overlays_ref = self.overlays.read(cx);
        let toasts = overlays_ref.toasts.clone();
        let active_dialog = overlays_ref
            .active_dialog
            .current()
            .map(|(dialog, open)| (dialog.ty(), open));
        let confirm_delete = overlays_ref
            .confirm_delete
            .current()
            .map(|(target, open)| (target.clone(), open));
        let mut host = OverlayHost::new();

        match active_dialog {
            Some((ActiveDialogType::Onboarding, _)) => {
                let dialog = self.ensure_onboarding_dialog(cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            Some((ActiveDialogType::QuickSearch, _)) => {
                let dialog = self.ensure_quick_search(cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            Some((ActiveDialogType::ResumeSession, _)) => {
                let dialog = self.ensure_resume_session(cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            Some((ActiveDialogType::ProjectHistory, _)) => {
                let dialog = self.ensure_project_history(cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            Some((ActiveDialogType::Settings, _)) => {
                let dialog = self.ensure_settings_dialog(cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            Some((ActiveDialogType::ImageLightbox, _)) => {
                let lb = self.ensure_image_lightbox(cx);
                host = host.mount(OverlayLayer::Lightbox, lb);
            }
            Some((ActiveDialogType::AddWorkspace, _)) => {
                let dialog = self.ensure_add_workspace(window, cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            Some((ActiveDialogType::BotForm, _)) => {
                let dialog = self.ensure_bot_form(window, cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            Some((ActiveDialogType::BotAutomationForm, _)) => {
                let dialog = self.ensure_bot_automation_form(cx);
                host = host.mount(OverlayLayer::Dialog, dialog);
            }
            None => {}
        }

        if let Some((target, is_open)) = confirm_delete {
            host = host.mount(
                OverlayLayer::Confirm,
                self.render_confirm_overlay(target, is_open, cx),
            );
        }

        let remote_peers = self.store.read(cx).remote_peers_store().clone();

        let pending_pairing = remote_peers.read(cx).pending_approval().map(|req| {
            (
                req.device_name.clone(),
                req.device_id.clone(),
                req.platform,
                req.sas_code.clone(),
                req.mutual,
            )
        });

        if let Some((device_name, device_id, platform, sas_code, mutual)) = pending_pairing {
            let theme = cx.theme().clone();
            let grouped_id = format_grouped_device_id(device_id.as_str());
            let platform_label = remote_platform_label(platform);

            let title = if mutual {
                "Approve Mutual Computer Pairing"
            } else {
                "Approve Device Pairing"
            };

            let message = format!(
                "{device_name} ({platform_label}, {grouped_id}) wants to pair with this computer. Verify that the security code matches on both devices."
            );
            let rp_approve = remote_peers.clone();
            let rp_reject = remote_peers;

            let sas_body = v_stack(6.0)
                .w_full()
                .items_center()
                .pad_xy(12.0, 12.0)
                .surface(8.0, theme.border_subtle, theme.bg_control)
                .child(text_el(11.0, theme.fg_muted, "Verification Code (SAS)"))
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(px(24.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.fg_primary)
                        .child(sas_code),
                );

            host = host.mount(
                OverlayLayer::Confirm,
                ConfirmDialog::new("remote-pairing-approval", title, message)
                    .open(true)
                    .tone(ConfirmTone::Neutral)
                    .confirm_label("Approve")
                    .cancel_label("Reject")
                    .custom_body(sas_body)
                    .on_confirm(move |_window, cx| {
                        rp_approve.update(cx, |rp, cx| rp.resolve_pairing_approval(true, cx));
                    })
                    .on_cancel(move |_window, cx| {
                        rp_reject.update(cx, |rp, cx| rp.resolve_pairing_approval(false, cx));
                    }),
            );
        }

        let has_visible_toasts = toasts.read(cx).has_visible_entries();

        if let Some(((), is_open)) = self.update_card_presence.current()
            && let Some(card) = render_update_notification_card(
                self.updater.clone(),
                self.store.clone(),
                is_open,
                self.update_card_presence.open_epoch(),
                cx,
            )
        {
            host = host.mount(OverlayLayer::Toast, card);
        }

        if has_visible_toasts {
            host = host.mount(
                OverlayLayer::Toast,
                ToastViewport::new(toasts).top_offset(px(TITLEBAR_HEIGHT + 12.0)),
            );
        }

        host
    }
}
