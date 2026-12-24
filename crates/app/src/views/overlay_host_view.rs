//! Independent GPUI sub-view that hosts all root overlays (modal dialogs, confirmation prompts,
//! update notification card, and toast viewport).
//!
//! Isolating overlay, toast, and updater observations inside this entity prevents toasts, confirm
//! checkbox toggles, modal transitions, and updater download ticks from triggering root
//! `MainView::render()`.

use gpui::{
    AppContext, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Subscription, Window, px,
};
use nmd_chat_ui::{ImageActionNotice, ImageLightboxEvent, ImageLightboxView};
use nmd_i18n::{UiLocale, tr};
use nmd_ui::{OverlayHost, OverlayLayer, Theme, ToastViewport};

use super::add_workspace_dialog::AddWorkspaceDialog;
use super::bot_create_dialog::BotFormDialog;
use super::onboarding_dialog::OnboardingDialog;
use super::project_history_dialog::ProjectHistoryDialog;
use super::quick_search_dialog::QuickSearchDialog;
use super::resume_session_dialog::ResumeSessionDialog;
use super::settings_dialog::SettingsDialog;
use super::settings_helpers::OverlayToastExt;
use super::shell_overlays::{ActiveDialog, ActiveDialogType, ShellOverlayState};
use super::update_card::render_update_notification_card;
use super::workspace_view::WorkspaceView;
use crate::app_state::AppState;
use crate::update::UpdaterController;
use crate::window::TITLEBAR_HEIGHT;

#[derive(Clone, Copy, Debug)]
pub(crate) enum OverlayHostEvent {
    AllModalsClosed,
    ConfirmedWindowClose { quit_app: bool },
}

pub(crate) struct ShellOverlayHostInit {
    pub store: Entity<AppState>,
    pub overlays: Entity<ShellOverlayState>,
    pub updater: Entity<UpdaterController>,
    pub workspace_view: Entity<WorkspaceView>,
    pub quick_search: Entity<QuickSearchDialog>,
    pub resume_session: Entity<ResumeSessionDialog>,
    pub project_history: Entity<ProjectHistoryDialog>,
    pub settings_dialog: Entity<SettingsDialog>,
    pub onboarding_dialog: Entity<OnboardingDialog>,
    pub image_lightbox: Entity<ImageLightboxView>,
}

pub(crate) struct ShellOverlayHostView {
    pub(super) confirm_focus_handle: FocusHandle,
    pub(super) store: Entity<AppState>,
    pub(super) overlays: Entity<ShellOverlayState>,
    pub(super) updater: Entity<UpdaterController>,
    pub(super) workspace_view: Entity<WorkspaceView>,
    quick_search: Entity<QuickSearchDialog>,
    resume_session: Entity<ResumeSessionDialog>,
    project_history: Entity<ProjectHistoryDialog>,
    settings_dialog: Entity<SettingsDialog>,
    onboarding_dialog: Entity<OnboardingDialog>,
    image_lightbox: Entity<ImageLightboxView>,
    add_workspace: Entity<AddWorkspaceDialog>,
    bot_form: Entity<BotFormDialog>,
    last_busy_chat_count: usize,
    last_updater_card_shown: bool,
    last_open_dialog: Option<ActiveDialogType>,
    image_lightbox_was_mounted: bool,
    confirm_was_open: bool,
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
            store,
            overlays,
            updater,
            workspace_view,
            quick_search,
            resume_session,
            project_history,
            settings_dialog,
            onboarding_dialog,
            image_lightbox,
        } = init;

        let add_workspace =
            cx.new(|cx| AddWorkspaceDialog::new(store.clone(), overlays.clone(), window, cx));

        let bot_form = cx.new(|cx| BotFormDialog::new(store.clone(), overlays.clone(), window, cx));

        let last_busy_chat_count = store.read(cx).busy_chat_count();
        let last_updater_card_shown = updater.read(cx).should_show_floating_card();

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

                if this.updater.read(cx).should_show_floating_card() {
                    cx.notify();
                }
            }
        });

        let updater_sub = cx.observe(&updater, |this, updater, cx| {
            let shown = updater.read(cx).should_show_floating_card();

            if shown || this.last_updater_card_shown {
                this.last_updater_card_shown = shown;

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
                if this.last_open_dialog == Some(ActiveDialogType::ImageLightbox) {
                    this.image_lightbox
                        .update(cx, |lightbox, cx| lightbox.set_open(false, cx));
                }

                if this.last_open_dialog == Some(ActiveDialogType::AddWorkspace) {
                    this.add_workspace
                        .update(cx, |dialog, cx| dialog.set_open(false, cx));
                }

                if this.last_open_dialog == Some(ActiveDialogType::BotForm) {
                    this.bot_form
                        .update(cx, |dialog, cx| dialog.set_open(false, cx));
                }

                if let Some(dialog) = open_dialog {
                    match dialog {
                        ActiveDialog::AddWorkspace => {
                            this.add_workspace
                                .update(cx, |d, cx| d.focus_on_open(window, cx));
                        }
                        ActiveDialog::BotForm(bot_id) => {
                            this.bot_form
                                .update(cx, |d, cx| d.open_for_bot(bot_id, window, cx));
                        }
                        ActiveDialog::QuickSearch => {
                            this.quick_search
                                .update(cx, |d, cx| d.reset_and_focus(window, cx));
                        }
                        ActiveDialog::ResumeSession {
                            workspace_id,
                            source_chat_id,
                        } => {
                            this.resume_session.update(cx, |d, cx| {
                                d.open_and_focus(workspace_id, source_chat_id, window, cx);
                            });
                        }
                        ActiveDialog::ProjectHistory(ws_id) => {
                            this.project_history
                                .update(cx, |d, cx| d.reset_and_focus(ws_id, window, cx));
                        }
                        ActiveDialog::Settings => {
                            this.settings_dialog
                                .update(cx, |d, cx| d.focus_on_open(window, cx));
                        }
                        ActiveDialog::Onboarding(mode) => {
                            this.onboarding_dialog
                                .update(cx, |d, cx| d.open_and_focus(mode, window, cx));
                        }
                        ActiveDialog::ImageLightbox(payload) => {
                            this.image_lightbox
                                .update(cx, |lb, cx| lb.open_payload(payload, cx));

                            let handle = this.image_lightbox.focus_handle(cx);

                            window.focus(&handle, cx);
                        }
                    }
                }
            }

            if confirm_open && !this.confirm_was_open {
                window.focus(&this.confirm_focus_handle, cx);
            }

            if !lightbox_mounted && this.image_lightbox_was_mounted {
                this.image_lightbox
                    .update(cx, |lightbox, cx| lightbox.release_resources(cx));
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

        let lightbox_sub = cx.subscribe(&image_lightbox, |this, _lb, event, cx| match event {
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
            ImageLightboxEvent::OpenFile(path) => cx.open_with_system(path),
            ImageLightboxEvent::RevealFile(path) => cx.reveal_path(path),
        });

        let toast_queue = overlays.read(cx).toasts.clone();
        let toast_sub = cx.observe(&toast_queue, |_this, _toasts, cx| cx.notify());
        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        let (initial_dialog, initial_lightbox_mounted, initial_confirm_open) = {
            let state = overlays.read(cx);

            (
                state
                    .active_dialog
                    .current()
                    .and_then(|(dialog, open)| open.then(|| dialog.ty())),
                state.is_image_lightbox_mounted(),
                state.is_confirm_open(),
            )
        };

        Self {
            confirm_focus_handle: cx.focus_handle(),
            store,
            overlays,
            updater,
            workspace_view,
            quick_search,
            resume_session,
            project_history,
            settings_dialog,
            onboarding_dialog,
            image_lightbox,
            add_workspace,
            bot_form,
            last_busy_chat_count,
            last_updater_card_shown,
            last_open_dialog: initial_dialog,
            image_lightbox_was_mounted: initial_lightbox_mounted,
            confirm_was_open: initial_confirm_open,
            _subscriptions: vec![
                store_sub,
                updater_sub,
                overlay_sub,
                lightbox_sub,
                toast_sub,
                theme_sub,
                locale_sub,
            ],
        }
    }

    pub(super) fn emit_confirmed_window_close(&mut self, quit_app: bool, cx: &mut Context<Self>) {
        cx.emit(OverlayHostEvent::ConfirmedWindowClose { quit_app });
    }
}

impl Render for ShellOverlayHostView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
                host = host.mount(OverlayLayer::Dialog, self.onboarding_dialog.clone());
            }
            Some((ActiveDialogType::QuickSearch, _)) => {
                host = host.mount(OverlayLayer::Dialog, self.quick_search.clone());
            }
            Some((ActiveDialogType::ResumeSession, _)) => {
                host = host.mount(OverlayLayer::Dialog, self.resume_session.clone());
            }
            Some((ActiveDialogType::ProjectHistory, _)) => {
                host = host.mount(OverlayLayer::Dialog, self.project_history.clone());
            }
            Some((ActiveDialogType::Settings, _)) => {
                host = host.mount(OverlayLayer::Dialog, self.settings_dialog.clone());
            }
            Some((ActiveDialogType::ImageLightbox, _)) => {
                host = host.mount(OverlayLayer::Lightbox, self.image_lightbox.clone());
            }
            Some((ActiveDialogType::AddWorkspace, _)) => {
                host = host.mount(OverlayLayer::Dialog, self.add_workspace.clone());
            }
            Some((ActiveDialogType::BotForm, _)) => {
                host = host.mount(OverlayLayer::Dialog, self.bot_form.clone());
            }
            None => {}
        }

        if let Some((target, is_open)) = confirm_delete {
            host = host.mount(
                OverlayLayer::Confirm,
                self.render_confirm_overlay(target, is_open, cx),
            );
        }

        let has_visible_toasts = toasts.read(cx).has_visible_entries();

        if let Some(card) =
            render_update_notification_card(self.updater.clone(), self.store.clone(), cx)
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
