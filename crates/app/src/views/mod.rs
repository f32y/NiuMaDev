//! Root window view composed of flat parallel `PaneSlot` islands, a resizable sidebar split,
//! and an isolated `ShellOverlayHostView` overlay layer.

pub(crate) use self::shell_overlays::{ShellOverlayState, TerminalControlCommand};
pub(crate) use self::workspace_view::WorkspaceView;

mod add_workspace_dialog;
mod app_actions;
mod bot_create_dialog;
mod bot_panel;
mod cache_expiry;
mod chat_draft;
mod chat_stream;
mod clipboard_media;
mod composer_view;
mod confirm_overlays;
mod feed_view;
mod new_chat_view;
mod onboarding_dialog;
mod overlay_host_view;
mod picker_helpers;
mod quick_search_dialog;
mod quota_helpers;
mod remote_peer_view;
mod right_sidebar;
mod settings_about;
mod settings_appearance;
mod settings_chat_recap;
mod settings_dialog;
mod settings_general;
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
mod update_presenter;
mod view_helpers;
mod workspace_history_dialog;
mod workspace_icon;
mod workspace_view;

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, OperatingSystem, ParentElement, Render, Styled, Subscription, Task, Window, div,
    px,
};
use gpui_tokio::Tokio;
use nmd_app_core::{LifecycleRequest, TabCloseScope};
#[cfg(not(test))]
use nmd_base::id::ChatId;
#[cfg(not(test))]
use nmd_terminal::detect_terminal_profiles;
use nmd_ui::{
    ActiveTheme, CollapsiblePane, PaneEdge, PaneSlot, ResizableSplit, SCROLLBAR_TRACK_WIDTH,
    StyledExt, v_flex,
};
#[cfg(not(test))]
use tracing::warn;

use self::app_actions::{AppActions, TabCloseDispatch};
use self::feed_view::FeedView;
use self::new_chat_view::NewChatView;
#[cfg(not(test))]
use self::onboarding_dialog::OnboardingMode;
use self::overlay_host_view::{OverlayHostEvent, ShellOverlayHostInit, ShellOverlayHostView};
use self::remote_peer_view::RemotePeerView;
use self::sidebar_view::{SidebarEvent, SidebarView};
use self::topbar_view::{TopbarEvent, TopbarLeftCluster, TopbarRightCluster, TopbarView};
use crate::app_runtime::{AppRuntime, ShellStateSnapshot};
use crate::app_state::{
    ActiveSurface, AppState, HostTarget, SIDEBAR_DEFAULT_WIDTH, SIDEBAR_MAX_WIDTH,
    SIDEBAR_MIN_WIDTH, ShellLayoutSlice, display_chat_title,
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
    new_chat_view: Entity<NewChatView>,
    remote_peer_view: Option<Entity<RemotePeerView>>,
    remote_target_active: bool,
    overlay_host: Entity<ShellOverlayHostView>,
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

    /// Creates the root view with a preloaded shell state snapshot produced off the UI thread.
    pub fn new_with_shell_state(
        started_at: Instant,
        bridge: AppRuntime,
        snapshot: ShellStateSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let updater_config = UpdaterRuntimeConfig::for_app(bridge.data_dir());

        Self::new_with_shell_state_and_updater_config(
            started_at,
            bridge,
            snapshot,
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
        let snapshot = bridge
            .take_initial_shell_state()
            .expect("initial SQLite shell state should load");

        Self::new_with_shell_state_and_updater_config(
            started_at,
            bridge,
            snapshot,
            updater_config,
            window,
            cx,
        )
    }

    fn new_with_shell_state_and_updater_config(
        started_at: Instant,
        bridge: AppRuntime,
        snapshot: ShellStateSnapshot,
        updater_config: UpdaterRuntimeConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let appearance = window.appearance();
        let initial_visible = window.is_visible();
        let initial_active = window.is_window_active();
        let initial_refresh_interval = window.refresh_interval(cx);

        let store = cx.new(|cx| AppState::from_snapshot(bridge.clone(), snapshot, appearance, cx));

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
        let workspace_view = cx.new(|cx| {
            WorkspaceView::new(store.clone(), overlays.clone(), topbar.clone(), window, cx)
        });
        let topbar_left_cluster =
            cx.new(|cx| TopbarLeftCluster::new(store.clone(), overlays.clone(), window, cx));

        let topbar_right_cluster = cx.new(|cx| {
            TopbarRightCluster::new(
                store.clone(),
                overlays.clone(),
                nmd_ui::AsyncWeakEntity::from_entity(&topbar),
                workspace_view.downgrade(),
                window,
                cx,
            )
        });

        let sidebar = cx.new(|cx| {
            SidebarView::new(
                store.clone(),
                overlays.clone(),
                workspace_view.downgrade(),
                window,
                cx,
            )
        });

        let feed_view = cx.new(|cx| FeedView::new(store.clone(), overlays.clone(), cx));

        let new_chat_view = cx.new(|cx| {
            NewChatView::new(
                store.clone(),
                overlays.clone(),
                nmd_ui::AsyncWeakEntity::from_entity(&workspace_view),
                window,
                cx,
            )
        });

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

        let remote_peers_store = store.read(cx).remote_peers_store().clone();
        let remote_target_active = matches!(
            remote_peers_store.read(cx).active_target(),
            HostTarget::Remote(_)
        );

        let remote_peers_sub = cx.observe(&remote_peers_store, |this, rp, cx| {
            let is_remote = matches!(rp.read(cx).active_target(), HostTarget::Remote(_));
            if this.remote_target_active != is_remote {
                this.remote_target_active = is_remote;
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

        let visibility_sub = window.observe_window_visibility(move |visibility, _window, cx| {
            let visible = visibility.is_visible();
            store_for_visibility.update(cx, |store, cx| {
                store.set_window_visible(visible, cx);
            });
        });

        let store_for_display = store.clone();

        let display_sub = window.observe_window_display(move |window, cx| {
            let interval = window.refresh_interval(cx);
            store_for_display.update(cx, |store, cx| {
                store.set_display_refresh_interval(interval, cx);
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

            if active {
                this.new_chat_view.update(cx, |view, cx| {
                    view.refresh_git_branch_if_active(cx);
                });
            }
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

            if allow_close_hook.get()
                || AppActions::with_workspace(
                    &store_for_close,
                    &overlays_for_close,
                    &workspace_for_close,
                    cx,
                )
                .request_tab_close(TabCloseScope::Window { quit_app: false })
                    == (TabCloseDispatch::RequestWindowClose { quit_app: false })
            {
                let bridge = store_for_close.read(cx).runtime();
                bridge.shutdown_all_terminals();
                if cx.platform_info().os != OperatingSystem::Mac {
                    bridge.cleanup_temporary_workspaces_detached();
                }
                return true;
            }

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
        }

        let overlay_host = cx.new(|cx| {
            ShellOverlayHostView::new(
                ShellOverlayHostInit {
                    started_at,
                    store: store.clone(),
                    overlays: overlays.clone(),
                    updater: updater.clone(),
                    workspace_view: workspace_view.clone(),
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
                        if this.remote_target_active {
                            let remote_peers = this.store.read(cx).remote_peers_store().clone();
                            remote_peers.update(cx, |rp, cx| {
                                rp.set_active_target(HostTarget::Local, cx);
                            });
                        }

                        this.workspace_view.update(cx, |workspace, cx| {
                            workspace.schedule_focus_composer_on_interaction(cx);
                        });
                    }
                    SidebarEvent::NewChatClicked => {
                        this.new_chat_view.update(cx, |view, cx| {
                            view.schedule_focus_composer(cx);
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
            new_chat_view,
            remote_peer_view: None,
            remote_target_active,
            overlay_host,
            animate_sidebar: false,
            allow_window_close,
            window_bounds_save_task: None,
            _subscriptions: vec![
                store_sub,
                remote_peers_sub,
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

    fn actions<'a>(&self, cx: &'a mut App) -> AppActions<'a, 'static> {
        AppActions::with_workspace(&self.store, &self.overlays, &self.workspace_view, cx)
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

        if self
            .actions(cx)
            .request_tab_close(TabCloseScope::Window { quit_app })
            == (TabCloseDispatch::RequestWindowClose { quit_app })
        {
            self.perform_confirmed_window_close(quit_app, window, cx);
        }
    }

    pub(crate) fn request_close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout_slice.active_surface == ActiveSurface::NewChat {
            self.store.update(cx, |store, cx| {
                store.set_surface(ActiveSurface::Workspace, cx);
            });
            self.restore_default_focus(window, cx);
            return;
        }

        if self.actions(cx).request_close_active_tab().is_none() {
            self.request_window_close(false, window, cx);
        }
    }

    fn request_archive_active_chat(&mut self, cx: &mut Context<Self>) {
        if self.layout_slice.active_surface != ActiveSurface::Workspace {
            return;
        }
        let Some((chat_id, title)) = self.store.read(cx).active_chat().map(|chat| {
            (
                chat.chat_id.clone(),
                display_chat_title(&chat.title, cx).to_string(),
            )
        }) else {
            return;
        };

        self.actions(cx)
            .request_lifecycle(LifecycleRequest::ArchiveChat { chat_id, title }, None);
    }

    fn create_terminal_or_prompt_workspace(&mut self, cx: &mut Context<Self>) {
        self.actions(cx).request_lifecycle(
            LifecycleRequest::CreateTerminal {
                workspace_id: None,
                profile_id: None,
            },
            None,
        );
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

        self.actions(cx).request_toggle_terminal_drawer(chat_id);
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

    fn restore_default_focus(&self, window: &mut Window, cx: &mut App) {
        if self.store.read(cx).active_surface() == ActiveSurface::NewChat {
            let handle = self.new_chat_view.read(cx).composer_focus_handle(cx);
            window.focus(&handle, cx);
            return;
        }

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

    fn open_new_chat_surface(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.set_surface(ActiveSurface::NewChat, cx);
        });
        let handle = self.new_chat_view.read(cx).composer_focus_handle(cx);
        window.focus(&handle, cx);
    }
}

impl Focusable for MainView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.remote_target_active && self.remote_peer_view.is_none() {
            let store = self.store.clone();
            let overlays = self.overlays.clone();
            self.remote_peer_view = Some(cx.new(|cx| RemotePeerView::new(store, overlays, cx)));
        }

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
                v_flex()
                    .relative()
                    .size_full()
                    .child(PaneSlot::fill(sidebar))
                    .child(PaneSlot::overlay_right(
                        sidebar_scrollbar,
                        SCROLLBAR_TRACK_WIDTH,
                    ))
                    .into_any_element()
            });

        let main_slot = if self.remote_target_active {
            let remote_view = self
                .remote_peer_view
                .clone()
                .expect("remote_peer_view initialized when remote_target_active");

            v_flex()
                .flex_min_w_0()
                .min_h_0()
                .size_full()
                .child(PaneSlot::fill(remote_view))
                .into_any_element()
        } else {
            match active_surface {
                ActiveSurface::Workspace => div()
                    .flex_min_w_0()
                    .min_h_0()
                    .size_full()
                    .child(self.workspace_view.clone())
                    .into_any_element(),
                ActiveSurface::Feed => v_flex()
                    .flex_min_w_0()
                    .min_h_0()
                    .size_full()
                    .child(PaneSlot::height(self.topbar.clone(), px(TITLEBAR_HEIGHT)))
                    .child(PaneSlot::fill(self.feed_view.clone()))
                    .into_any_element(),
                ActiveSurface::NewChat => v_flex()
                    .flex_min_w_0()
                    .min_h_0()
                    .size_full()
                    .child(PaneSlot::height(self.topbar.clone(), px(TITLEBAR_HEIGHT)))
                    .child(PaneSlot::fill(self.new_chat_view.clone()))
                    .into_any_element(),
            }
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

        let root = v_flex()
            .relative()
            .size_full()
            .bg(theme.bg_frame)
            .font(theme.ui_font())
            .text_color(theme.fg_primary)
            .track_focus(&self.focus_handle)
            .key_context("Workspace")
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.remote_target_active {
                    return;
                }

                let surface = this.layout_slice.active_surface;

                if surface == ActiveSurface::Feed {
                    return;
                }
                if this.overlays.read(cx).has_blocking_modal()
                    || this.workspace_view.read(cx).has_pending_trust_modal()
                    || this.sidebar.read(cx).is_renaming()
                    || this.topbar.read(cx).is_renaming()
                {
                    return;
                }

                let bare_escape = event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.shift
                    && !event.keystroke.modifiers.platform;

                if surface == ActiveSurface::NewChat {
                    if bare_escape
                        && this
                            .new_chat_view
                            .update(cx, |view, cx| view.dismiss_transient_ui(Some(window), cx))
                    {
                        cx.stop_propagation();
                    }

                    return;
                }

                let mut handled = this.workspace_view.update(cx, |workspace, cx| {
                    workspace.handle_question_key_down(event, window, cx)
                });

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

                if this.layout_slice.active_surface == ActiveSurface::NewChat {
                    let handle = this.new_chat_view.read(cx).composer_focus_handle(cx);
                    window.focus(&handle, cx);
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
                if this.layout_slice.active_surface == ActiveSurface::NewChat {
                    this.new_chat_view.update(cx, |view, cx| {
                        let _ = view.toggle_model_picker(window, cx);
                    });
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
            .on_action(cx.listener(|this, _: &StopGeneration, window, cx| {
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }
                this.workspace_view.update(cx, |workspace, cx| {
                    let _ = workspace.cancel_active_turn_if_running(Some(window), cx);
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
                if this.overlays.read(cx).has_blocking_modal() {
                    return;
                }
                this.open_new_chat_surface(window, cx);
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
