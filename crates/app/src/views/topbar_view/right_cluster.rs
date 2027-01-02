//! Floating top-right shell cluster (right-sidebar toggle, overflow menu, and Windows controls).

use gpui::{
    Anchor, Context, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement, Render,
    Styled, Subscription, WeakEntity, Window, div, point, px,
};
use nmd_base::id::ChatId;
use nmd_i18n::tr;
use nmd_platform::capabilities::capabilities;
use nmd_ui::{
    ActiveTheme, AsyncWeakEntity, ContextMenuItem, IconButton, IconName, PopoverMenu,
    SystemFontCatalogStore, UiSize, h_stack,
};

use crate::app_state::{
    ActiveSurface, AppState, HostTarget, PlatformFontDefaults, RemotePeersStore, TopbarSlice,
    display_chat_title,
};
use crate::shortcuts::{ACTION_NAV_TOGGLE_RIGHT_SIDEBAR, tooltip_for_action};
use crate::views::app_actions::{AppActions, copy_chat_markdown, export_chat_markdown};
use crate::views::topbar_view::windows_controls::resolve_windows_caption_font;
use crate::views::topbar_view::{InlineRenameTarget, TopbarView};
use crate::views::view_helpers::observe_theme_locale;
use crate::views::{ShellOverlayState, WorkspaceView};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RightClusterSlice {
    active_surface: ActiveSurface,
    chat_id: Option<ChatId>,
    chat_title: Option<String>,
    active_chat_hibernated: bool,
    has_active_terminal: bool,
    active_chat_right_panel_open: bool,
    is_remote_target: bool,
    remote_has_bot: bool,
    remote_bot_panel_open: bool,
}

impl RightClusterSlice {
    fn from_slices(slice: &TopbarSlice, rp: &RemotePeersStore) -> Self {
        let is_remote_target = matches!(rp.active_target(), HostTarget::Remote(_));
        let remote_has_bot = is_remote_target && rp.selected_remote_bot().is_some();

        Self {
            active_surface: slice.active_surface,
            chat_id: slice.chat_id.clone(),
            chat_title: slice.chat_title.clone(),
            active_chat_hibernated: slice.active_chat_hibernated,
            has_active_terminal: slice.active_terminal.is_some(),
            active_chat_right_panel_open: slice.active_chat_right_panel_open,
            is_remote_target,
            remote_has_bot,
            remote_bot_panel_open: remote_has_bot && rp.remote_bot_panel_open(),
        }
    }
}

/// Floating top-right shell cluster pinned to the window's top-right edge, hosting the
/// right-sidebar toggle, overflow menu, and Windows native-styled caption controls.
pub(crate) struct TopbarRightCluster {
    store: Entity<AppState>,
    remote_peers: Entity<RemotePeersStore>,
    overlays: Entity<ShellOverlayState>,
    topbar: AsyncWeakEntity<TopbarView>,
    workspace: WeakEntity<WorkspaceView>,
    last_slice: RightClusterSlice,
    last_data_revision: u64,
    last_right_panel_revision: u64,
    last_remote_peers_revision: u64,
    is_maximized: bool,
    is_fullscreen: bool,
    pub(super) is_window_active: bool,
    pub(super) windows_caption_font: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl TopbarRightCluster {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        topbar: AsyncWeakEntity<TopbarView>,
        workspace: WeakEntity<WorkspaceView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let remote_peers = store.read(cx).remote_peers_store().clone();

        let (last_slice, last_data_revision, last_right_panel_revision, last_remote_peers_revision) = {
            let s = store.read(cx);
            let rp = remote_peers.read(cx);
            let slice = s.topbar_slice();

            (
                RightClusterSlice::from_slices(&slice, rp),
                s.data_revision(),
                s.right_panel_revision(),
                rp.revision(),
            )
        };

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let data_rev = s.data_revision();
            let right_panel_rev = s.right_panel_revision();

            if data_rev == this.last_data_revision {
                if right_panel_rev != this.last_right_panel_revision {
                    this.last_right_panel_revision = right_panel_rev;

                    let next_right_open = this
                        .last_slice
                        .chat_id
                        .as_ref()
                        .is_some_and(|chat_id| s.is_right_panel_open(chat_id));

                    if this.last_slice.active_chat_right_panel_open != next_right_open {
                        this.last_slice.active_chat_right_panel_open = next_right_open;
                        cx.notify();
                    }
                }

                return;
            }

            this.last_data_revision = data_rev;
            this.last_right_panel_revision = right_panel_rev;
            let rp = this.remote_peers.read(cx);
            let next = RightClusterSlice::from_slices(&s.topbar_slice(), rp);

            if this.last_slice != next {
                this.last_slice = next;
                cx.notify();
            }
        });

        let remote_peers_sub = cx.observe(&remote_peers, |this, rp, cx| {
            let rp_ref = rp.read(cx);
            let rev = rp_ref.revision();

            if rev == this.last_remote_peers_revision {
                return;
            }

            this.last_remote_peers_revision = rev;
            let is_remote_target = matches!(rp_ref.active_target(), HostTarget::Remote(_));
            let remote_has_bot = is_remote_target && rp_ref.selected_remote_bot().is_some();
            let remote_bot_panel_open = remote_has_bot && rp_ref.remote_bot_panel_open();

            if this.last_slice.is_remote_target != is_remote_target
                || this.last_slice.remote_has_bot != remote_has_bot
                || this.last_slice.remote_bot_panel_open != remote_bot_panel_open
            {
                this.last_slice.is_remote_target = is_remote_target;
                this.last_slice.remote_has_bot = remote_has_bot;
                this.last_slice.remote_bot_panel_open = remote_bot_panel_open;
                cx.notify();
            }
        });

        let [theme_sub, locale_sub] = observe_theme_locale(cx);
        let mut subscriptions = vec![store_sub, remote_peers_sub, theme_sub, locale_sub];

        let has_windows_controls = capabilities().has_windows_caption_controls;
        let is_maximized = has_windows_controls && window.is_maximized();
        let is_fullscreen = has_windows_controls && window.is_fullscreen();
        let is_window_active = !has_windows_controls || window.is_window_active();

        let windows_caption_font = if has_windows_controls {
            resolve_windows_caption_font(cx)
        } else {
            None
        };

        if has_windows_controls {
            let platform_font_sub = cx.observe_global::<PlatformFontDefaults>(|this, cx| {
                let next_font = resolve_windows_caption_font(cx);
                if this.windows_caption_font != next_font {
                    this.windows_caption_font = next_font;
                    cx.notify();
                }
            });

            let font_sub = cx.observe_global::<SystemFontCatalogStore>(|this, cx| {
                let next_font = resolve_windows_caption_font(cx);
                if this.windows_caption_font != next_font {
                    this.windows_caption_font = next_font;
                    cx.notify();
                }
            });

            let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
                let next_maximized = window.is_maximized();
                let next_fullscreen = window.is_fullscreen();

                if this.is_maximized != next_maximized || this.is_fullscreen != next_fullscreen {
                    this.is_maximized = next_maximized;
                    this.is_fullscreen = next_fullscreen;
                    cx.notify();
                }
            });

            let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
                let next_active = window.is_window_active();
                if this.is_window_active != next_active {
                    this.is_window_active = next_active;
                    cx.notify();
                }
            });

            subscriptions.push(platform_font_sub);
            subscriptions.push(font_sub);
            subscriptions.push(bounds_sub);
            subscriptions.push(activation_sub);
        }

        Self {
            store,
            remote_peers,
            overlays,
            topbar,
            workspace,
            last_slice,
            last_data_revision,
            last_right_panel_revision,
            last_remote_peers_revision,
            is_maximized,
            is_fullscreen,
            is_window_active,
            windows_caption_font,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for TopbarRightCluster {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let slice = self.last_slice.clone();
        let show_windows_controls =
            capabilities().has_windows_caption_controls && !window.is_fullscreen();

        let right_padding = if show_windows_controls {
            px(8.0)
        } else {
            px(12.0)
        };

        let store_for_menu = self.store.clone();
        let overlays_for_menu = self.overlays.clone();
        let overlays_add_ws = self.overlays.clone();
        let overlays_settings = self.overlays.clone();
        let topbar_for_menu = self.topbar.clone();
        let menu_slice = slice.clone();

        let more_menu = PopoverMenu::new("topbar-more-menu")
            .attach(Anchor::BottomRight)
            .anchor(Anchor::TopRight)
            .offset(point(px(0.0), px(4.0)))
            .trigger(
                IconButton::new("topbar-more-menu-btn", IconName::EllipsisVertical)
                    .debug_selector(|| "topbar-more-menu-trigger".to_string())
                    .size(UiSize::Sm)
                    .ghost(),
            )
            .items(move |_window, cx| {
                let mut items = Vec::new();

                if menu_slice.active_surface == ActiveSurface::Workspace
                    && let Some(chat_id) = menu_slice.chat_id.clone()
                {
                    let store_export = store_for_menu.clone();
                    let overlays_export = overlays_for_menu.clone();
                    let chat_for_export = chat_id.clone();

                    items.push(
                        ContextMenuItem::action(
                            tr!(cx, "chat.export_markdown"),
                            move |_window, cx| {
                                export_chat_markdown(
                                    &store_export,
                                    &overlays_export,
                                    &chat_for_export,
                                    cx,
                                );
                            },
                        )
                        .with_icon(IconName::FileText)
                        .with_debug_selector("topbar-export-md"),
                    );

                    let store_copy = store_for_menu.clone();
                    let overlays_copy = overlays_for_menu.clone();
                    let chat_for_copy = chat_id.clone();

                    items.push(
                        ContextMenuItem::action(
                            tr!(cx, "chat.copy_markdown"),
                            move |_window, cx| {
                                copy_chat_markdown(&store_copy, &overlays_copy, &chat_for_copy, cx);
                            },
                        )
                        .with_icon(IconName::Copy)
                        .with_debug_selector("topbar-copy-md"),
                    );

                    let topbar_rename = topbar_for_menu.clone();
                    let title_for_rename =
                        display_chat_title(menu_slice.chat_title.as_deref().unwrap_or(""), cx)
                            .to_string();

                    items.push(
                        ContextMenuItem::action(tr!(cx, "chat.rename"), move |window, cx| {
                            let chat_id = chat_id.clone();
                            let title = title_for_rename.clone();

                            topbar_rename.defer_update_in(window, cx, move |this, window, cx| {
                                this.begin_inline_rename(
                                    InlineRenameTarget::Chat(chat_id),
                                    &title,
                                    window,
                                    cx,
                                );
                            });
                        })
                        .with_icon(IconName::Pencil)
                        .with_debug_selector("topbar-rename-chat"),
                    );

                    items.push(ContextMenuItem::Separator);
                }

                items.push(
                    ContextMenuItem::action(tr!(cx, "workspace.add"), move |_window, cx| {
                        overlays_add_ws.update(cx, |overlays, cx| {
                            overlays.open_add_workspace(cx);
                        });
                    })
                    .with_icon(IconName::Folder),
                );

                items.push(ContextMenuItem::Separator);

                items.push(
                    ContextMenuItem::action(tr!(cx, "nav.settings"), move |_window, cx| {
                        overlays_settings.update(cx, |overlays, cx| {
                            overlays.open_settings(cx);
                        });
                    })
                    .with_icon(IconName::Settings),
                );

                items
            });

        let mut controls = h_stack(4.0)
            .pl(px(8.0))
            .pr(right_padding)
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if slice.active_surface == ActiveSurface::Workspace && slice.is_remote_target {
            if slice.remote_has_bot {
                let remote_peers = self.remote_peers.clone();
                let right_open = slice.remote_bot_panel_open;
                let right_tip = tr!(cx, "side_chat.toggle_panel");

                controls = controls.child(
                    IconButton::new("topbar-toggle-right-sidebar", IconName::PanelRight)
                        .debug_selector(|| "topbar-toggle-right-sidebar".to_string())
                        .size(UiSize::Sm)
                        .ghost()
                        .accent_selected(right_open)
                        .icon_size(px(15.0))
                        .stop_propagation()
                        .tooltip(tooltip_for_action(
                            right_tip,
                            ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
                        ))
                        .on_click(move |_ev, _window, cx| {
                            remote_peers.update(cx, |rp, cx| {
                                rp.toggle_remote_bot_panel_open(cx);
                            });
                        }),
                );
            }
        } else if slice.active_surface == ActiveSurface::Workspace
            && !slice.has_active_terminal
            && !slice.active_chat_hibernated
            && let Some(right_chat_id) = slice.chat_id
        {
            let store_right = self.store.clone();
            let overlays_right = self.overlays.clone();
            let workspace_right = self.workspace.clone();
            let right_open = slice.active_chat_right_panel_open;
            let right_tip = tr!(cx, "side_chat.toggle_panel");

            controls = controls.child(
                IconButton::new("topbar-toggle-right-sidebar", IconName::PanelRight)
                    .debug_selector(|| "topbar-toggle-right-sidebar".to_string())
                    .size(UiSize::Sm)
                    .ghost()
                    .accent_selected(right_open)
                    .icon_size(px(15.0))
                    .stop_propagation()
                    .tooltip(tooltip_for_action(
                        right_tip,
                        ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
                    ))
                    .on_click(move |_ev, window, cx| {
                        AppActions::with_weak_workspace(
                            &store_right,
                            &overlays_right,
                            &workspace_right,
                            cx,
                        )
                        .request_toggle_right_sidebar(right_chat_id.clone(), Some(window));
                    }),
            );
        }

        controls = controls.child(more_menu);

        let root = div()
            .debug_selector(|| "topbar-right-cluster".to_string())
            .flex()
            .items_center()
            .h_full()
            .bg(theme.bg_frame)
            .child(controls);

        if show_windows_controls {
            root.child(self.render_windows_controls(window, cx))
        } else {
            root
        }
    }
}
