//! Minimal breadcrumb topbar (`Workspace / Chat Title`) with back/forward history,
//! sidebar toggle, inline title rename, and overflow menu.

pub(crate) use self::left_cluster::TopbarLeftCluster;
pub(crate) use self::right_cluster::TopbarRightCluster;

mod breadcrumb;
mod left_cluster;
mod right_cluster;
mod windows_controls;

use gpui::{
    AnimationExt, Context, Entity, EventEmitter, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Render, SpringAnimation, SpringPlayback, Styled, Subscription,
    WeakEntity, Window, WindowControlArea, div, px,
};
use nmd_base::id::{BotId, ChatId, DeviceId, TerminalId};
use nmd_i18n::tr;
use nmd_platform::capabilities::capabilities;
use nmd_ui::{
    ActiveTheme, CollapsiblePaneMotion, IconButton, IconName, RenderCounter, ResizableSplit,
    StyledExt, UiSize, h_between_gap, h_stack,
};

use crate::app_state::{ActiveSurface, AppState, HostTarget, RemotePeersStore, TopbarSlice};
use crate::shortcuts::{ACTION_TERMINAL_TOGGLE_DRAWER, tooltip_for_action};
use crate::views::app_actions::{AppActions, InlineRenameController};
use crate::views::view_helpers::observe_theme_locale;
use crate::views::{INSET_MARGIN, ShellOverlayState, WorkspaceView};
use crate::window::{MACOS_TITLEBAR_LEFT_INSET, WINDOWS_CAPTION_BUTTON_WIDTH};

/// Width of the 4 left-cluster icon buttons (`4 * 28 + 3 * 2 = 118`) plus `8px` right padding.
const LEFT_CLUSTER_BUTTONS_PX: f32 = 126.0;

/// Returns the total width occupied by the floating top-left navigation cluster.
fn topbar_left_cluster_width_px(window: &Window) -> f32 {
    let show_macos_traffic_lights =
        capabilities().has_macos_traffic_lights && !window.is_fullscreen();

    let left_inset = if show_macos_traffic_lights {
        MACOS_TITLEBAR_LEFT_INSET + 6.0
    } else {
        12.0
    };

    left_inset + LEFT_CLUSTER_BUTTONS_PX
}

/// Returns the horizontal width occupied by the left sidebar and its split divider when open.
pub(crate) fn sidebar_occupied_width_px(sidebar_open: bool, sidebar_width_px: f32) -> f32 {
    if sidebar_open {
        sidebar_width_px + f32::from(ResizableSplit::DEFAULT_THICKNESS)
    } else {
        0.0
    }
}

/// Returns the left titlebar inset needed for a workspace-edge header to clear the floating
/// top-left navigation cluster (and macOS traffic lights when not fullscreen).
pub(crate) fn topbar_left_inset_px(
    sidebar_open: bool,
    sidebar_width_px: f32,
    window: &Window,
) -> Pixels {
    let occupied_left = sidebar_occupied_width_px(sidebar_open, sidebar_width_px);
    px((topbar_left_cluster_width_px(window) - occupied_left).max(0.0) + 8.0)
}

/// Returns the horizontal width reserved on the window's top-right edge for the floating
/// right cluster (optional right-panel toggle, overflow menu, and Windows caption buttons).
pub(crate) fn topbar_right_cluster_reserve_px(
    has_right_panel_toggle: bool,
    window: &Window,
) -> f32 {
    let show_windows_controls =
        capabilities().has_windows_caption_controls && !window.is_fullscreen();

    let buttons_px = if has_right_panel_toggle { 60.0 } else { 28.0 };

    if show_windows_controls {
        let caption_px = 3.0 * WINDOWS_CAPTION_BUTTON_WIDTH;
        8.0 + buttons_px + 8.0 + caption_px
    } else {
        8.0 + buttons_px + 12.0
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum TopbarEvent {
    InlineRenameEnded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum InlineRenameTarget {
    Chat(ChatId),
    Terminal(TerminalId),
    RemoteChat { host_id: DeviceId, chat_id: ChatId },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RemoteBreadcrumbState {
    pub host_id: DeviceId,
    pub host_name: String,
    pub workspace_name: Option<String>,
    pub chat_id: Option<ChatId>,
    pub chat_title: Option<String>,
    pub bot_id: Option<BotId>,
    pub bot_name: Option<String>,
    pub bot_panel_open: bool,
}

impl RemoteBreadcrumbState {
    fn from_store(rp: &RemotePeersStore) -> Option<Self> {
        let HostTarget::Remote(host_id) = rp.active_target() else {
            return None;
        };

        let peer = rp.peer(host_id)?;

        let selected_chat_id = rp
            .selected_remote_chat()
            .filter(|(h, _)| h == host_id)
            .map(|(_, cid)| cid.clone());

        let selected_chat = selected_chat_id
            .as_ref()
            .and_then(|cid| peer.chats.iter().find(|c| &c.chat_id == cid));

        let selected_bot = rp
            .selected_remote_bot()
            .filter(|(h, _)| h == host_id)
            .and_then(|(_, bid)| peer.bots.iter().find(|b| &b.bot_id == bid));

        let workspace_name = selected_chat
            .and_then(|c| peer.workspaces.iter().find(|w| w.id == c.workspace_id))
            .map(|w| w.name.clone());

        let chat_title = selected_chat
            .map(|c| c.display_title().to_string())
            .or_else(|| {
                selected_bot.and_then(|bot| {
                    rp.selected_remote_bot_chat_title()
                        .map(str::to_string)
                        .or_else(|| Some(bot.name.clone()))
                })
            });

        Some(Self {
            host_id: host_id.clone(),
            host_name: peer.host_name.clone(),
            workspace_name,
            chat_id: selected_chat_id,
            chat_title,
            bot_id: selected_bot.map(|b| b.bot_id.clone()),
            bot_name: selected_bot.map(|b| b.name.clone()),
            bot_panel_open: selected_bot.is_some() && rp.remote_bot_panel_open(),
        })
    }
}

/// Main-column titlebar row hosting the breadcrumb, inline rename input, and main-pane
/// actions (Find in chat, bottom terminal drawer toggle, or standalone terminal controls).
/// Left/right insets animate in sync with the left and right collapsible sidebars so content
/// never collides with the floating top-left / top-right corner clusters.
pub(crate) struct TopbarView {
    pub(super) store: Entity<AppState>,
    pub(super) overlays: Entity<ShellOverlayState>,
    workspace: Option<WeakEntity<WorkspaceView>>,
    last_slice: TopbarSlice,
    last_data_revision: u64,
    last_sidebar_width_revision: u64,
    last_right_panel_revision: u64,
    last_remote_peers_revision: u64,
    pub(super) remote_active_target: HostTarget,
    pub(super) remote_breadcrumb: Option<RemoteBreadcrumbState>,
    pub(super) inline_rename: InlineRenameController<InlineRenameTarget>,
    animate_left_inset: bool,
    animate_right_inset: bool,
    is_fullscreen: bool,
    render_count: RenderCounter,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TopbarEvent> for TopbarView {}

impl TopbarView {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            last_slice,
            last_data_revision,
            last_sidebar_width_revision,
            last_right_panel_revision,
        ) = {
            let s = store.read(cx);

            (
                s.topbar_slice(),
                s.data_revision(),
                s.sidebar_width_revision(),
                s.right_panel_revision(),
            )
        };

        let (inline_rename, [rename_sub, rename_blur_sub]) = InlineRenameController::new(
            tr!(cx, "chat.title_placeholder"),
            window,
            cx,
            Self::commit_inline_rename,
            Self::cancel_inline_rename,
        );

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let data_rev = s.data_revision();
            let width_rev = s.sidebar_width_revision();
            let right_panel_rev = s.right_panel_revision();

            if data_rev == this.last_data_revision && width_rev == this.last_sidebar_width_revision
            {
                if right_panel_rev != this.last_right_panel_revision {
                    this.last_right_panel_revision = right_panel_rev;

                    let next_right_open = this
                        .last_slice
                        .chat_id
                        .as_ref()
                        .is_some_and(|chat_id| s.is_right_panel_open(chat_id));

                    if this.last_slice.active_chat_right_panel_open != next_right_open {
                        this.last_slice.active_chat_right_panel_open = next_right_open;
                        this.animate_right_inset = true;
                        cx.notify();
                    }
                }

                return;
            }

            this.last_data_revision = data_rev;
            this.last_sidebar_width_revision = width_rev;
            this.last_right_panel_revision = right_panel_rev;
            let next = s.topbar_slice();

            if this.last_slice != next {
                if next.sidebar_open != this.last_slice.sidebar_open {
                    this.animate_left_inset = true;
                } else if next.sidebar_width_px != this.last_slice.sidebar_width_px {
                    this.animate_left_inset = false;
                }

                let switched_context = next.active_surface != this.last_slice.active_surface
                    || next.chat_id != this.last_slice.chat_id
                    || next.active_terminal.is_some() != this.last_slice.active_terminal.is_some();

                if switched_context {
                    this.animate_right_inset = false;
                } else if next.active_chat_right_panel_open
                    != this.last_slice.active_chat_right_panel_open
                {
                    this.animate_right_inset = true;
                }

                this.inline_rename.clear_if(|target| match target {
                    InlineRenameTarget::Chat(id) => next.chat_id.as_ref() != Some(id),
                    InlineRenameTarget::Terminal(id) => {
                        next.active_terminal.as_ref().map(|t| &t.id) != Some(id)
                    }
                    InlineRenameTarget::RemoteChat { .. } => false,
                });

                this.last_slice = next;
                cx.notify();
            }
        });

        let remote_peers = store.read(cx).remote_peers_store().clone();

        let (last_remote_peers_revision, remote_active_target, remote_breadcrumb) = {
            let rp = remote_peers.read(cx);

            (
                rp.revision(),
                rp.active_target().clone(),
                RemoteBreadcrumbState::from_store(rp),
            )
        };

        let remote_peers_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rp_ref = rp.read(cx);
            let rev = rp_ref.revision();

            if rev == this.last_remote_peers_revision {
                return;
            }

            this.last_remote_peers_revision = rev;
            let next_target = rp_ref.active_target();
            let next_breadcrumb = RemoteBreadcrumbState::from_store(rp_ref);

            if &this.remote_active_target == next_target
                && this.remote_breadcrumb == next_breadcrumb
            {
                return;
            }

            let prev_remote_open = this
                .remote_breadcrumb
                .as_ref()
                .is_some_and(|b| b.bot_panel_open);
            let next_remote_open = next_breadcrumb.as_ref().is_some_and(|b| b.bot_panel_open);

            let switched_remote_bot = this
                .remote_breadcrumb
                .as_ref()
                .and_then(|b| b.bot_id.as_ref())
                != next_breadcrumb.as_ref().and_then(|b| b.bot_id.as_ref())
                || &this.remote_active_target != next_target;

            if switched_remote_bot {
                this.animate_right_inset = false;
            } else if prev_remote_open != next_remote_open {
                this.animate_right_inset = true;
            }

            this.remote_active_target = next_target.clone();
            this.remote_breadcrumb = next_breadcrumb;

            this.inline_rename.clear_if(|target| match target {
                InlineRenameTarget::RemoteChat { host_id, chat_id } => !this
                    .remote_breadcrumb
                    .as_ref()
                    .is_some_and(|b| &b.host_id == host_id && b.chat_id.as_ref() == Some(chat_id)),
                _ => false,
            });

            cx.notify();
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);

        let mut subscriptions = vec![
            store_sub,
            remote_peers_sub,
            theme_sub,
            locale_sub,
            rename_sub,
            rename_blur_sub,
        ];

        let is_fullscreen = window.is_fullscreen();

        if capabilities().uses_custom_titlebar_chrome {
            // Notify only when fullscreen flips so left/right cluster reserves update
            // without redrawing during window resize or streaming.
            let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
                let next_fullscreen = window.is_fullscreen();

                if this.is_fullscreen != next_fullscreen {
                    this.is_fullscreen = next_fullscreen;
                    this.animate_left_inset = false;
                    this.animate_right_inset = false;
                    cx.notify();
                }
            });
            subscriptions.push(bounds_sub);
        }

        Self {
            store,
            overlays,
            workspace: None,
            last_slice,
            last_data_revision,
            last_sidebar_width_revision,
            last_right_panel_revision,
            last_remote_peers_revision,
            remote_active_target,
            remote_breadcrumb,
            inline_rename,
            animate_left_inset: false,
            animate_right_inset: false,
            is_fullscreen,
            render_count: RenderCounter::new(),
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn set_workspace(&mut self, workspace: WeakEntity<WorkspaceView>) {
        self.workspace = Some(workspace);
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    pub(crate) fn is_renaming(&self) -> bool {
        self.inline_rename.is_editing()
    }
}

impl Render for TopbarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.record();
        let theme = cx.theme();
        let slice = self.last_slice.clone();
        let breadcrumb = self.render_breadcrumb(&slice, cx);
        let left_inset_target =
            topbar_left_inset_px(slice.sidebar_open, slice.sidebar_width_px as f32, window);

        let left_inset_playback = if self.animate_left_inset {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let is_remote = matches!(self.remote_active_target, HostTarget::Remote(_));

        let (has_right_toggle, right_panel_open) = if is_remote {
            let has_bot = slice.active_surface == ActiveSurface::Workspace
                && self
                    .remote_breadcrumb
                    .as_ref()
                    .is_some_and(|b| b.bot_id.is_some());

            let open = self
                .remote_breadcrumb
                .as_ref()
                .is_some_and(|b| b.bot_panel_open);

            (has_bot, open)
        } else {
            let has_toggle = slice.active_surface == ActiveSurface::Workspace
                && slice.chat_id.is_some()
                && !slice.active_chat_hibernated
                && slice.active_terminal.is_none();

            (has_toggle, slice.active_chat_right_panel_open)
        };

        let outer_right_margin = if slice.active_surface == ActiveSurface::Workspace {
            INSET_MARGIN
        } else {
            0.0
        };

        let right_reserve_px = (topbar_right_cluster_reserve_px(has_right_toggle, window)
            - outer_right_margin)
            .max(0.0);

        let right_inset_target = if has_right_toggle && right_panel_open {
            px(4.0)
        } else {
            px(right_reserve_px)
        };

        let right_inset_playback = if self.animate_right_inset {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let mut main_controls = h_stack(4.0)
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if slice.active_surface == ActiveSurface::Workspace && is_remote {
            if self
                .remote_breadcrumb
                .as_ref()
                .is_some_and(|b| b.bot_id.is_some())
            {
                let remote_peers = self.store.read(cx).remote_peers_store().clone();
                let bot_tip = tr!(cx, "bot.open_panel");

                main_controls = main_controls.child(
                    IconButton::new("topbar-open-remote-bot-panel", IconName::Bot)
                        .debug_selector(|| "topbar-open-remote-bot-panel".to_string())
                        .size(UiSize::Sm)
                        .ghost()
                        .icon_size(px(15.0))
                        .icon_color(theme.accent)
                        .stop_propagation()
                        .tooltip_text(bot_tip)
                        .on_click(move |_ev, _window, cx| {
                            remote_peers.update(cx, |rp, cx| {
                                rp.set_remote_bot_panel_open(true, cx);
                            });
                        }),
                );
            }
        } else if slice.active_surface == ActiveSurface::Workspace {
            if let Some(term) = &slice.active_terminal
                && !term.hibernated
            {
                let clear_id = term.id.clone();
                let restart_id = term.id.clone();
                let store_clear = self.store.clone();
                let overlays_clear = self.overlays.clone();
                let workspace_clear = self.workspace.clone();
                let store_restart = self.store.clone();
                let overlays_restart = self.overlays.clone();
                let workspace_restart = self.workspace.clone();
                let clear_tip = tr!(cx, "terminal.clear");
                let restart_tip = tr!(cx, "terminal.restart");

                main_controls = main_controls
                    .child(
                        IconButton::new("topbar-terminal-clear", IconName::Trash)
                            .debug_selector(|| "topbar-terminal-clear".to_string())
                            .size(UiSize::Sm)
                            .ghost()
                            .stop_propagation()
                            .tooltip_text(clear_tip)
                            .on_click(move |_ev, _window, cx| {
                                AppActions::with_optional_weak_workspace(
                                    &store_clear,
                                    &overlays_clear,
                                    workspace_clear.as_ref(),
                                    cx,
                                )
                                .clear_terminal(clear_id.clone());
                            }),
                    )
                    .child(
                        IconButton::new("topbar-terminal-restart", IconName::RotateCcw)
                            .debug_selector(|| "topbar-terminal-restart".to_string())
                            .size(UiSize::Sm)
                            .ghost()
                            .stop_propagation()
                            .tooltip_text(restart_tip)
                            .on_click(move |_ev, _window, cx| {
                                AppActions::with_optional_weak_workspace(
                                    &store_restart,
                                    &overlays_restart,
                                    workspace_restart.as_ref(),
                                    cx,
                                )
                                .restart_terminal(restart_id.clone());
                            }),
                    );
            } else if let Some(chat_id) = slice.chat_id.clone()
                && !slice.active_chat_hibernated
            {
                if let Some(bot_id) = slice.active_chat_bot_id.clone() {
                    let store_bot_panel = self.store.clone();
                    let chat_id_bot = chat_id.clone();
                    let bot_tip = tr!(cx, "bot.open_panel");

                    main_controls = main_controls.child(
                        IconButton::new("topbar-open-bot-panel", IconName::Bot)
                            .debug_selector(|| "topbar-open-bot-panel".to_string())
                            .size(UiSize::Sm)
                            .ghost()
                            .icon_size(px(15.0))
                            .icon_color(theme.accent)
                            .stop_propagation()
                            .tooltip_text(bot_tip)
                            .on_click(move |_ev, _window, cx| {
                                store_bot_panel.update(cx, |store, cx| {
                                    store.open_bot_panel_tab(&chat_id_bot, bot_id.clone(), cx);
                                });
                            }),
                    );
                }

                let store_drawer = self.store.clone();
                let overlays_drawer = self.overlays.clone();
                let drawer_open = slice.active_chat_drawer_open;
                let drawer_tip = tr!(cx, "terminal.toggle_drawer");

                main_controls = main_controls.child(
                    IconButton::new("topbar-toggle-terminal-drawer", IconName::PanelBottom)
                        .debug_selector(|| "topbar-toggle-terminal-drawer".to_string())
                        .size(UiSize::Sm)
                        .ghost()
                        .accent_selected(drawer_open)
                        .icon_size(px(15.0))
                        .stop_propagation()
                        .tooltip(tooltip_for_action(
                            drawer_tip,
                            ACTION_TERMINAL_TOGGLE_DRAWER,
                        ))
                        .on_click(move |_ev, _window, cx| {
                            AppActions::new(&store_drawer, &overlays_drawer, cx)
                                .request_toggle_terminal_drawer(chat_id.clone());
                        }),
                );
            }
        }

        let left_spacer = div().h_full().flex_shrink_0().with_spring(
            "topbar-left-inset-spring",
            SpringAnimation::new(CollapsiblePaneMotion::DEFAULT_SPRING)
                .to(left_inset_target)
                .with_epsilon(0.5)
                .playback(left_inset_playback),
            |spacer, current_width: Pixels| spacer.w(current_width.max(px(0.0))),
        );

        let right_spacer = div().h_full().flex_shrink_0().with_spring(
            "topbar-right-inset-spring",
            SpringAnimation::new(CollapsiblePaneMotion::DEFAULT_SPRING)
                .to(right_inset_target)
                .with_epsilon(0.5)
                .playback(right_inset_playback),
            |spacer, current_width: Pixels| spacer.w(current_width.max(px(0.0))),
        );

        let mut root = div()
            .debug_selector(|| "topbar-main-header".to_string())
            .flex()
            .items_center()
            .size_full()
            .bg(theme.bg_frame);

        if capabilities().uses_custom_titlebar_chrome {
            root = root.window_control_area(WindowControlArea::Drag);
        }

        root.child(left_spacer)
            .child(
                h_between_gap(12.0)
                    .flex_min_w_0()
                    .child(breadcrumb)
                    .child(main_controls),
            )
            .child(right_spacer)
    }
}
