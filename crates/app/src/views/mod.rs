//! Root window view composed of flat parallel `PaneSlot` islands, a resizable sidebar split,
//! and an isolated `ShellOverlayHostView` overlay layer.

pub(crate) use self::shell_overlays::{ShellOverlayState, TerminalControlCommand};
pub(crate) use self::workspace_view::WorkspaceView;

mod add_workspace_dialog;
mod bot_create_dialog;
mod bot_panel;
mod cache_expiry;
mod clipboard_media;
mod composer_view;
mod confirm_overlays;
mod content_view;
mod feed_view;
mod onboarding_dialog;
mod overlay_host_view;
mod project_history_dialog;
mod quick_search_dialog;
mod quota_helpers;
mod resume_session_dialog;
mod right_sidebar;
mod settings_about;
mod settings_appearance;
mod settings_chat_recap;
mod settings_dialog;
mod settings_helpers;
mod settings_mcp;
mod settings_memory_panel;
mod settings_notifications;
mod settings_providers;
mod settings_remote;
mod settings_sessions;
mod settings_shortcuts;
mod settings_terminal;
mod settings_terminal_appearance;
mod settings_token_stats;
mod settings_usage;
mod settings_workspaces;
mod shell_overlays;
mod sidebar_view;
mod status_bar;
mod subagent_sheet;
mod terminal_panes;
mod token_stats_helpers;
mod topbar_view;
mod update_card;
mod workspace_view;

#[cfg(test)]
mod terminal_tests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, OperatingSystem, ParentElement, Render, SharedString, Styled, Subscription, Task,
    Window, div, px,
};
use gpui_tokio::Tokio;
use nmd_base::id::{ChatId, TerminalId};
use nmd_chat_ui::ImageLightboxView;
use nmd_i18n::tr;
#[cfg(not(test))]
use nmd_terminal::detect_terminal_profiles;
use nmd_ui::{
    ActiveTheme, CollapsiblePane, PaneEdge, PaneSlot, ResizableSplit, SCROLLBAR_TRACK_WIDTH,
};
#[cfg(not(test))]
use tracing::warn;

use self::content_view::ContentView;
use self::feed_view::FeedView;
use self::onboarding_dialog::OnboardingDialog;
#[cfg(not(test))]
use self::onboarding_dialog::OnboardingMode;
use self::overlay_host_view::{OverlayHostEvent, ShellOverlayHostInit, ShellOverlayHostView};
use self::project_history_dialog::ProjectHistoryDialog;
use self::quick_search_dialog::QuickSearchDialog;
use self::resume_session_dialog::ResumeSessionDialog;
use self::settings_dialog::SettingsDialog;
use self::settings_helpers::OverlayToastExt;
use self::sidebar_view::{SidebarEvent, SidebarView};
use self::topbar_view::{TopbarEvent, TopbarLeftCluster, TopbarRightCluster, TopbarView};
use crate::app_runtime::{AppRuntime, HydratedShellState};
use crate::app_state::{
    ActiveSurface, AppState, SIDEBAR_DEFAULT_WIDTH, SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH,
    ShellLayoutSlice, TerminalSummary, display_chat_title, is_chat_busy,
};
#[cfg(not(test))]
use crate::cli::CliAction;
#[cfg(not(test))]
use crate::ipc::subscribe_cli_actions;
#[cfg(not(test))]
use crate::notifications::subscribe_notification_activations;
use crate::shortcuts::{
    AddWorkspace, ArchiveCurrentChat, CloseTab, CloseWindow, FindInChat, FocusOrQuoteComposer,
    FocusOrQuoteSideChat, ImportSessions, NavigateBack, NavigateForward, NewChat, NewTerminal,
    NextTab, OpenSettings, PrevTab, QuickSearch, Quit, SelectTab1, SelectTab2, SelectTab3,
    SelectTab4, SelectTab5, SelectTab6, SelectTab7, SelectTab8, SelectTab9, StopGeneration,
    ToggleAppearance, ToggleModelPicker, ToggleRightSidebar, ToggleSidebar, ToggleTerminalDrawer,
    ZoomIn, ZoomOut, ZoomReset,
};
use crate::update::{AppUpdateStatus, UpdaterController, UpdaterRuntimeConfig};
use crate::window::{TITLEBAR_HEIGHT, capture_window_bounds};

pub(crate) const INSET_MARGIN: f32 = 8.0;

/// Top-level application view hosted by the main desktop window.
pub struct MainView {
    focus_handle: FocusHandle,
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    #[cfg(test)]
    updater: Entity<UpdaterController>,
    layout_slice: ShellLayoutSlice,
    topbar: Entity<TopbarView>,
    topbar_left_cluster: Entity<TopbarLeftCluster>,
    topbar_right_cluster: Entity<TopbarRightCluster>,
    sidebar: Entity<SidebarView>,
    workspace_view: Entity<WorkspaceView>,
    feed_view: Entity<FeedView>,
    preview_view: Entity<ContentView>,
    overlay_host: Entity<ShellOverlayHostView>,
    #[cfg(test)]
    quick_search: Entity<QuickSearchDialog>,
    #[cfg(test)]
    resume_session: Entity<ResumeSessionDialog>,
    #[cfg(test)]
    project_history: Entity<ProjectHistoryDialog>,
    #[cfg(test)]
    settings_dialog: Entity<SettingsDialog>,
    #[cfg(test)]
    onboarding_dialog: Entity<OnboardingDialog>,
    #[cfg(test)]
    image_lightbox: Entity<ImageLightboxView>,
    animate_sidebar: bool,
    allow_window_close: Rc<Cell<bool>>,
    window_bounds_save_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    /// Creates the root view with a caller-supplied `AppRuntime` (used by isolated tests).
    #[cfg(test)]
    pub fn new_with_bridge(
        started_at: Instant,
        bridge: AppRuntime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updater_config = UpdaterRuntimeConfig::for_app(bridge.data_dir());

        Self::new_with_bridge_and_updater_config(started_at, bridge, updater_config, window, cx)
    }

    /// Creates the root view with a pre-hydrated shell state produced off the UI thread.
    pub fn new_with_hydrated_bridge(
        started_at: Instant,
        bridge: AppRuntime,
        hydrated: HydratedShellState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updater_config = UpdaterRuntimeConfig::for_app(bridge.data_dir());

        Self::new_with_hydrated_bridge_and_updater_config(
            started_at,
            bridge,
            hydrated,
            updater_config,
            window,
            cx,
        )
    }

    /// Creates the root view with a caller-supplied `AppRuntime` and `UpdaterRuntimeConfig`.
    #[cfg(test)]
    pub fn new_with_bridge_and_updater_config(
        started_at: Instant,
        bridge: AppRuntime,
        updater_config: UpdaterRuntimeConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let hydrated = bridge
            .hydrate_initial_state()
            .expect("initial SQLite shell state should hydrate");

        Self::new_with_hydrated_bridge_and_updater_config(
            started_at,
            bridge,
            hydrated,
            updater_config,
            window,
            cx,
        )
    }

    fn new_with_hydrated_bridge_and_updater_config(
        started_at: Instant,
        bridge: AppRuntime,
        hydrated: HydratedShellState,
        updater_config: UpdaterRuntimeConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = window.appearance();
        let initial_visible = window.is_visible();
        let initial_active = window.is_window_active();
        let initial_refresh_interval = window.refresh_interval(cx);

        let store = cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, appearance, cx));

        store.update(cx, |store, cx| {
            store.set_display_refresh_interval(initial_refresh_interval, cx);
            store.set_window_visible(initial_visible, cx);
            store.set_window_active(initial_active, cx);
        });

        let overlays = cx.new(ShellOverlayState::new);

        let updater =
            cx.new(|cx| UpdaterController::new_with_config(store.clone(), updater_config, cx));

        let layout_slice = store.read(cx).shell_layout_slice();

        let topbar = cx.new(|cx| TopbarView::new(store.clone(), overlays.clone(), window, cx));

        let topbar_left_cluster =
            cx.new(|cx| TopbarLeftCluster::new(store.clone(), overlays.clone(), window, cx));

        let topbar_right_cluster = cx.new(|cx| {
            TopbarRightCluster::new(
                store.clone(),
                overlays.clone(),
                topbar.downgrade(),
                window,
                cx,
            )
        });

        let sidebar = cx.new(|cx| SidebarView::new(store.clone(), overlays.clone(), window, cx));

        let workspace_view = cx.new(|cx| {
            WorkspaceView::new(store.clone(), overlays.clone(), topbar.clone(), window, cx)
        });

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
                workspace_view.downgrade(),
                cx,
            )
        });

        let onboarding_dialog =
            cx.new(|cx| OnboardingDialog::new(store.clone(), overlays.clone(), cx));

        let lightbox_loader = bridge.image_byte_loader(cx);
        let image_lightbox = cx.new(|cx| ImageLightboxView::new(Some(lightbox_loader), cx));

        let store_for_boot = store.downgrade();

        bridge.boot_async_runtime(cx, move |outcome, async_cx| {
            let _ = store_for_boot.update(async_cx, |store, cx| {
                store.mark_runtime_ready(outcome, cx);
            });
        });

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).shell_layout_slice();

            if this.layout_slice != next {
                if next.sidebar_open != this.layout_slice.sidebar_open {
                    this.animate_sidebar = true;
                } else if next.sidebar_width_px != this.layout_slice.sidebar_width_px {
                    this.animate_sidebar = false;
                }

                this.layout_slice = next;

                cx.notify();
            }
        });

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
        let workspace_for_close = workspace_view.clone();
        let overlays_for_close = overlays.clone();

        window.on_window_should_close(cx, move |window, cx| {
            workspace_for_close.update(cx, |pane, cx| {
                pane.flush_pending_drafts(cx);
            });

            if let Some(bounds) = capture_window_bounds(window) {
                store_for_close.update(cx, |store, _| {
                    store.set_window_bounds(bounds);
                });
            }

            if allow_close_hook.get() {
                let bridge = store_for_close.read(cx).runtime();

                bridge.shutdown_all_terminals();

                if cx.platform_info().os != OperatingSystem::Mac {
                    bridge.cleanup_temporary_workspaces_detached();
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
                let bridge = store_for_close.read(cx).runtime();

                bridge.shutdown_all_terminals();

                if cx.platform_info().os != OperatingSystem::Mac {
                    bridge.cleanup_temporary_workspaces_detached();
                }

                return true;
            }

            overlays_for_close.update(cx, |overlays, cx| {
                overlays.confirm_close_window(busy_count, false, cx);
            });

            false
        });

        let updater_sub = cx.observe(&updater, |this, updater, cx| {
            if updater.read(cx).state().status == AppUpdateStatus::Installing {
                this.flush_pending_drafts(cx);
            }
        });

        let quit_sub = cx.on_app_quit(|this, cx| {
            this.flush_pending_drafts(cx);

            let bridge = this.store.read(cx).runtime().clone();

            bridge.shutdown_all_terminals();

            let shutdown_task = Tokio::spawn(cx, async move {
                bridge.shutdown().await;
            });

            async move {
                let _ = shutdown_task.await;
            }
        });

        let focus_handle = cx.focus_handle();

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
                while let Some(activation) = activation_rx.recv().await {
                    let _ = cx.update(|window, cx| {
                        if let Some(chat_id) = activation.activation_id.map(ChatId::from) {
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
                    let resolved_action = match action {
                        CliAction::Activate => None,
                        CliAction::Open { path } => {
                            let check_path = path.clone();

                            let is_dir = cx
                                .background_spawn(async move { check_path.is_dir() })
                                .await;

                            Some((path, is_dir))
                        }
                    };

                    let _ = cx.update(|window, cx| {
                        if let Some((path, is_dir)) = resolved_action {
                            if is_dir {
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

                        window.activate_window();
                        cx.activate(true);
                    });
                }
            })
            .detach();
        }

        #[cfg(not(test))]
        if store.read(cx).should_show_onboarding_on_startup() {
            overlays.update(cx, |overlays, cx| {
                overlays.open_onboarding(OnboardingMode::FirstLaunch, cx);
            });

            onboarding_dialog.update(cx, |dialog, cx| {
                dialog.open_and_focus(OnboardingMode::FirstLaunch, window, cx);
            });
        }

        let overlay_host = cx.new(|cx| {
            ShellOverlayHostView::new(
                ShellOverlayHostInit {
                    store: store.clone(),
                    overlays: overlays.clone(),
                    updater: updater.clone(),
                    workspace_view: workspace_view.clone(),
                    quick_search: quick_search.clone(),
                    resume_session: resume_session.clone(),
                    project_history: project_history.clone(),
                    settings_dialog: settings_dialog.clone(),
                    onboarding_dialog: onboarding_dialog.clone(),
                    image_lightbox: image_lightbox.clone(),
                },
                window,
                cx,
            )
        });

        let sidebar_sub =
            cx.subscribe_in(
                &sidebar,
                window,
                |this, _sidebar, event, window, cx| match event {
                    SidebarEvent::ChatTabClicked => {
                        this.workspace_view.update(cx, |workspace, cx| {
                            workspace.schedule_focus_composer_on_interaction(cx);
                        });
                    }
                    SidebarEvent::InlineRenameEnded => {
                        this.restore_default_focus(window, cx);
                    }
                },
            );

        let topbar_sub =
            cx.subscribe_in(
                &topbar,
                window,
                |this, _topbar, event, window, cx| match event {
                    TopbarEvent::InlineRenameEnded => {
                        this.restore_default_focus(window, cx);
                    }
                },
            );

        let overlay_host_sub = cx.subscribe_in(
            &overlay_host,
            window,
            |this, _host, event, window, cx| match event {
                OverlayHostEvent::AllModalsClosed => {
                    this.restore_default_focus(window, cx);
                }
                OverlayHostEvent::ConfirmedWindowClose { quit_app } => {
                    this.perform_confirmed_window_close(*quit_app, window, cx);
                }
            },
        );

        Self {
            focus_handle,
            store,
            overlays,
            #[cfg(test)]
            updater,
            layout_slice,
            topbar,
            topbar_left_cluster,
            topbar_right_cluster,
            sidebar,
            workspace_view,
            feed_view,
            preview_view,
            overlay_host,
            #[cfg(test)]
            quick_search,
            #[cfg(test)]
            resume_session,
            #[cfg(test)]
            project_history,
            #[cfg(test)]
            settings_dialog,
            #[cfg(test)]
            onboarding_dialog,
            #[cfg(test)]
            image_lightbox,
            animate_sidebar: false,
            allow_window_close,
            window_bounds_save_task: None,
            _subscriptions: vec![
                store_sub,
                sidebar_sub,
                topbar_sub,
                overlay_host_sub,
                appearance_sub,
                visibility_sub,
                display_sub,
                activation_sub,
                bounds_sub,
                updater_sub,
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
        self.flush_pending_drafts(cx);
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
                    self.overlays.toast_err(
                        "Close failed",
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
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
                    self.overlays.toast_err(
                        "Close failed",
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                }
            }
            ActiveCloseTarget::None => {
                self.request_window_close(false, window, cx);
            }
        }
    }

    fn request_archive_active_chat(&mut self, cx: &mut Context<Self>) {
        if self.layout_slice.active_surface != ActiveSurface::Workspace {
            return;
        }

        let Some((chat_id, display_title)) = self.store.read(cx).active_chat().map(|chat| {
            (
                chat.chat_id.clone(),
                display_chat_title(&chat.title, cx).to_string(),
            )
        }) else {
            return;
        };

        request_archive_chat(&self.store, &self.overlays, chat_id, display_title, cx);
    }

    fn create_terminal_or_prompt_workspace(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays
                .update(cx, |overlays, cx| overlays.open_add_workspace(cx));

            return;
        }

        if let Err(err) = self.store.update(cx, |store, cx| {
            store.create_terminal_tab(None, None, None, cx)
        }) {
            let title = tr!(cx, "terminal.spawn_failed_toast");

            self.overlays
                .toast_err(title, Some(SharedString::from(err.to_string())), cx);
        }
    }

    fn toggle_active_chat_drawer(&mut self, cx: &mut Context<Self>) {
        let Some(chat_id) = self
            .store
            .read(cx)
            .active_chat()
            .filter(|chat| !chat.hibernated)
            .map(|chat| chat.chat_id.clone())
        else {
            return;
        };

        if self.store.read(cx).is_right_panel_maximized(&chat_id) {
            self.store.update(cx, |store, cx| {
                store.set_right_panel_maximized(&chat_id, false, cx);
            });
        }

        if let Err(err) = self
            .store
            .update(cx, |store, cx| store.toggle_chat_drawer(&chat_id, cx))
        {
            let title = tr!(cx, "terminal.spawn_failed_toast");

            self.overlays
                .toast_err(title, Some(SharedString::from(err.to_string())), cx);
        }
    }

    pub(crate) fn flush_pending_drafts(&self, cx: &mut gpui::App) {
        self.workspace_view.update(cx, |pane, cx| {
            pane.flush_pending_drafts(cx);
        });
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
        self.flush_pending_drafts(cx);
        self.flush_window_bounds(window, cx);

        let bridge = self.store.read(cx).runtime();

        bridge.shutdown_all_terminals();

        if quit_app || cx.platform_info().os != OperatingSystem::Mac {
            bridge.cleanup_temporary_workspaces_detached();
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

    #[cfg(test)]
    pub fn state(&self) -> &Entity<AppState> {
        &self.store
    }

    #[cfg(test)]
    pub fn active_surface(&self, cx: &App) -> ActiveSurface {
        self.store.read(cx).active_surface()
    }

    #[cfg(test)]
    pub fn set_surface(&self, surface: ActiveSurface, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.set_surface(surface, cx);
        });
    }

    #[cfg(test)]
    pub fn toggle_quick_appearance(&self, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.toggle_quick_appearance(cx);
        });
    }

    #[cfg(test)]
    pub fn toggle_locale(&self, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.toggle_locale(cx);
        });
    }

    #[cfg(test)]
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

    fn restore_default_focus(&self, window: &mut Window, cx: &mut App) {
        if self.workspace_view.update(cx, |workspace, cx| {
            workspace.focus_active_side_input_if_maximized(window, cx)
        }) {
            return;
        }

        let workspace = self.workspace_view.read(cx);

        if workspace.can_focus_composer_on_interaction(cx) {
            let handle = workspace.composer_focus_handle(cx);

            window.focus(&handle, cx);
        } else {
            window.focus(&self.focus_handle, cx);
        }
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
                self.overlays.toast_err(
                    "Failed to create conversation",
                    Some(err.to_string().into()),
                    cx,
                );
            }
        }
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

        let store_live = self.store.clone();
        let store_commit = self.store.clone();

        let sidebar = self.sidebar.clone();
        let sidebar_scrollbar = self.sidebar.read(cx).scrollbar_view().clone();

        let animated_sidebar = CollapsiblePane::new("main-sidebar", PaneEdge::Left)
            .open(sidebar_open)
            .size(px(sidebar_width))
            .animate(self.animate_sidebar)
            .debug_selector("main-sidebar-animated-wrapper")
            .resizable(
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
            )
            .child(move |_open_size| {
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .size_full()
                    .child(PaneSlot::fill(sidebar))
                    .child(PaneSlot::overlay_right(
                        sidebar_scrollbar,
                        SCROLLBAR_TRACK_WIDTH,
                    ))
                    .into_any_element()
            });

        let main_slot = match active_surface {
            ActiveSurface::Workspace => div()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .size_full()
                .child(self.workspace_view.clone())
                .into_any_element(),
            ActiveSurface::Feed => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .size_full()
                .child(PaneSlot::height(self.topbar.clone(), px(TITLEBAR_HEIGHT)))
                .child(PaneSlot::fill(self.feed_view.clone()))
                .into_any_element(),
            ActiveSurface::Gallery => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .size_full()
                .child(PaneSlot::height(self.topbar.clone(), px(TITLEBAR_HEIGHT)))
                .child(PaneSlot::fill(self.preview_view.clone()))
                .into_any_element(),
        };

        let body = div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(animated_sidebar)
            .child(main_slot);

        macro_rules! bind_select_tabs {
            ($el:expr, $( ($action:ty, $idx:expr) ),+ $(,)?) => {{
                let mut el = $el;
                $(
                    el = el.on_action(cx.listener(|this, _: &$action, _window, cx| {
                        this.store
                            .update(cx, |store, cx| store.select_workspace_tab_index($idx, cx));

                        this.workspace_view.update(cx, |workspace, cx| {
                            workspace.schedule_focus_composer_on_interaction(cx);
                        });
                    }));
                )+
                el
            }};
        }

        let root = div()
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

                let mut handled = this.workspace_view.update(cx, |workspace, cx| {
                    workspace.handle_question_key_down(event, window, cx)
                });

                let bare_escape = event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.shift
                    && !event.keystroke.modifiers.platform;

                if !handled && bare_escape {
                    handled = this.workspace_view.update(cx, |workspace, cx| {
                        workspace.handle_global_escape_stop(window, cx)
                    });
                }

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
            .on_action(cx.listener(|this, _: &FindInChat, window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                this.workspace_view.update(cx, |workspace, cx| {
                    workspace.open_active_chat_find(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &FocusOrQuoteComposer, window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                this.workspace_view.update(cx, |workspace, cx| {
                    workspace.focus_or_quote_composer(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &FocusOrQuoteSideChat, window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                this.workspace_view.update(cx, |workspace, cx| {
                    workspace.focus_or_quote_side_chat(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleModelPicker, window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                this.workspace_view.update(cx, |workspace, cx| {
                    workspace.toggle_active_model_picker(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &ArchiveCurrentChat, _window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                this.request_archive_active_chat(cx);
            }))
            .on_action(cx.listener(|this, _: &StopGeneration, _window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                this.workspace_view.update(cx, |workspace, cx| {
                    let _ = workspace.cancel_active_turn_if_running(cx);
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

                this.overlays
                    .update(cx, |o, cx| o.open_external_sessions_settings(active_ws, cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _window, cx| {
                this.store.update(cx, |store, cx| store.toggle_sidebar(cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleRightSidebar, window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }

                this.workspace_view.update(cx, |workspace, cx| {
                    workspace.toggle_right_sidebar(window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &ToggleAppearance, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.toggle_quick_appearance(cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.step_font_sizes(1.0, cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.step_font_sizes(-1.0, cx));
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.reset_font_sizes(cx));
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
                this.store
                    .update(cx, |store, cx| store.cycle_workspace_tab(-1, cx));
            }))
            .on_action(cx.listener(|this, _: &NextTab, _window, cx| {
                this.store
                    .update(cx, |store, cx| store.cycle_workspace_tab(1, cx));
            }))
            .on_action(cx.listener(|this, _: &AddWorkspace, _window, cx| {
                this.overlays
                    .update(cx, |overlays, cx| overlays.open_add_workspace(cx));
            }))
            .on_action(cx.listener(|this, _: &NavigateBack, _window, cx| {
                this.store.update(cx, |store, cx| store.go_back(cx));
            }))
            .on_action(cx.listener(|this, _: &NavigateForward, _window, cx| {
                this.store.update(cx, |store, cx| store.go_forward(cx));
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                this.request_window_close(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Quit, window, cx| {
                this.request_window_close(true, window, cx);
            }));

        bind_select_tabs!(
            root,
            (SelectTab1, 1),
            (SelectTab2, 2),
            (SelectTab3, 3),
            (SelectTab4, 4),
            (SelectTab5, 5),
            (SelectTab6, 6),
            (SelectTab7, 7),
            (SelectTab8, 8),
            (SelectTab9, 9),
        )
        .child(body)
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .h(px(TITLEBAR_HEIGHT))
                .child(self.topbar_left_cluster.clone()),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .h(px(TITLEBAR_HEIGHT))
                .child(self.topbar_right_cluster.clone()),
        )
        .child(self.overlay_host.clone())
    }
}

pub(crate) fn request_archive_chat(
    store: &Entity<AppState>,
    overlays: &Entity<ShellOverlayState>,
    chat_id: ChatId,
    display_title: String,
    cx: &mut App,
) {
    let (can_archive, is_busy) = {
        let store_ref = store.read(cx);

        (
            store_ref.can_archive_chat_id(&chat_id),
            store_ref.is_chat_id_busy(&chat_id),
        )
    };

    if !can_archive {
        return;
    }

    if is_busy {
        overlays.update(cx, |overlays, cx| {
            overlays.confirm_archive_chat(chat_id, display_title, cx);
        });

        return;
    }

    match store.update(cx, |store, cx| store.archive_chat(&chat_id, cx)) {
        Ok(()) => {
            let title = tr!(cx, "chat.archived_toast");

            overlays.toast_ok(title, None, cx);
        }
        Err(err) => {
            overlays.toast_err("Archive failed", Some(err.to_string().into()), cx);
        }
    }
}
