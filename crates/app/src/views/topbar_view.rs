//! Minimal breadcrumb topbar (`Workspace / Chat Title`) with back/forward history,
//! sidebar toggle, inline title rename, and overflow menu.

use std::cell::Cell;
use std::path::PathBuf;
use std::{env, fs};

use anyhow::{Context as _, Result};
use gpui::{
    Anchor, AnimationExt, App, AppContext, ClipboardItem, Context, Entity, EventEmitter, Focusable,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Render, SharedString, SpringAnimation, SpringPlayback,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, WindowControlArea, div,
    point, px,
};
#[cfg(target_os = "windows")]
use gpui::{Hsla, Rgba, svg};
use nmd_base::id::{ChatId, TerminalId};
use nmd_chat_ui::{ChatExportMetadata, format_chat_as_markdown, sanitize_export_filename};
use nmd_i18n::{UiLocale, tr};
use nmd_platform::path::resolve_home_dir;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{
    ActiveTheme, Badge, CollapsiblePaneMotion, ContextMenuItem, Disableable, Icon, IconButton,
    IconName, PopoverMenu, PromptCaretIndicator, ResizableSplit, TextInputEvent, TextInputView,
    Theme, ToastTone, UiSize, UiTone, tooltip_text,
};
#[cfg(target_os = "windows")]
use nmd_ui::{SystemFontCatalogStore, system_font_catalog_snapshot};

use super::settings_helpers::OverlayToastExt;
use super::{INSET_MARGIN, ShellOverlayState};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::{
    ActiveSurface, AppState, TerminalRuntimeState, TopbarSlice, display_chat_title,
};
#[cfg(target_os = "windows")]
use crate::app_state::{PlatformFontDefaults, WINDOWS_CAPTION_FONT_CANDIDATES};
use crate::shortcuts::{
    ACTION_NAV_BACK, ACTION_NAV_FORWARD, ACTION_NAV_QUICK_SEARCH, ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
    ACTION_NAV_TOGGLE_SIDEBAR, ACTION_TERMINAL_TOGGLE_DRAWER, tooltip_for_action,
};
use crate::window::MACOS_TITLEBAR_LEFT_INSET;
#[cfg(target_os = "windows")]
use crate::window::WINDOWS_CAPTION_BUTTON_WIDTH;

/// Width of the 4 left-cluster icon buttons (`4 * 28 + 3 * 2 = 118`) plus `8px` right padding.
const LEFT_CLUSTER_BUTTONS_PX: f32 = 126.0;

/// Returns the total width occupied by the floating top-left navigation cluster.
fn topbar_left_cluster_width_px(window: &Window) -> f32 {
    let show_macos_traffic_lights = cfg!(target_os = "macos") && !window.is_fullscreen();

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
    #[cfg(target_os = "windows")]
    let show_windows_controls = !window.is_fullscreen();

    #[cfg(not(target_os = "windows"))]
    let show_windows_controls = {
        let _ = window;

        false
    };

    let buttons_px = if has_right_panel_toggle { 60.0 } else { 28.0 };

    if show_windows_controls {
        #[cfg(target_os = "windows")]
        let caption_px = 3.0 * WINDOWS_CAPTION_BUTTON_WIDTH;

        #[cfg(not(target_os = "windows"))]
        let caption_px = 0.0;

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
enum InlineRenameTarget {
    Chat(ChatId),
    Terminal(TerminalId),
}

/// Main-column titlebar row hosting the breadcrumb, inline rename input, and main-pane
/// actions (Find in chat, bottom terminal drawer toggle, or standalone terminal controls).
/// Left/right insets animate in sync with the left and right collapsible sidebars so content
/// never collides with the floating top-left / top-right corner clusters.
pub(crate) struct TopbarView {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    last_slice: TopbarSlice,
    last_data_revision: u64,
    last_sidebar_width_revision: u64,
    last_right_panel_revision: u64,
    rename_target: Option<InlineRenameTarget>,
    rename_input: Entity<TextInputView>,
    animate_left_inset: bool,
    animate_right_inset: bool,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    is_fullscreen: bool,
    render_count: Cell<usize>,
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

        let rename_input = cx.new(|cx| {
            TextInputView::new(cx)
                .inline()
                .placeholder(tr!(cx, "chat.title_placeholder"))
        });

        let rename_focus = rename_input.read(cx).focus_handle(cx);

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

                match &this.rename_target {
                    Some(InlineRenameTarget::Chat(id)) if next.chat_id.as_ref() != Some(id) => {
                        this.rename_target = None;
                    }
                    Some(InlineRenameTarget::Terminal(id))
                        if next.active_terminal.as_ref().map(|t| &t.id) != Some(id) =>
                    {
                        this.rename_target = None;
                    }
                    _ => {}
                }

                this.last_slice = next;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        let rename_sub = cx.subscribe_in(
            &rename_input,
            window,
            |this, input, event, window, cx| match event {
                TextInputEvent::Submit(_) => {
                    let value = input.read(cx).text().to_string();

                    this.commit_inline_rename(value, window, cx);
                }
                TextInputEvent::Escape => {
                    this.cancel_inline_rename(window, cx);
                }
                TextInputEvent::Changed(_) => {}
            },
        );

        let rename_blur_sub = cx.on_blur(&rename_focus, window, |this, window, cx| {
            this.cancel_inline_rename(window, cx);
        });

        #[cfg_attr(
            not(any(target_os = "windows", target_os = "macos")),
            allow(unused_mut)
        )]
        let mut subscriptions = vec![
            store_sub,
            theme_sub,
            locale_sub,
            rename_sub,
            rename_blur_sub,
        ];

        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let is_fullscreen = {
            let is_fullscreen = window.is_fullscreen();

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

            is_fullscreen
        };

        Self {
            store,
            overlays,
            last_slice,
            last_data_revision,
            last_sidebar_width_revision,
            last_right_panel_revision,
            rename_target: None,
            rename_input,
            animate_left_inset: false,
            animate_right_inset: false,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            is_fullscreen,
            render_count: Cell::new(0),
            _subscriptions: subscriptions,
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    #[cfg(test)]
    pub(crate) fn rename_input(&self) -> &Entity<TextInputView> {
        &self.rename_input
    }

    pub(crate) fn is_renaming(&self) -> bool {
        self.rename_target.is_some()
    }

    fn begin_inline_rename(
        &mut self,
        target: InlineRenameTarget,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rename_target = Some(target);

        let title = current_title.to_string();

        self.rename_input.update(cx, |input, cx| {
            input.set_text(title, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn release_rename_focus_if_focused(&self, window: &Window, cx: &mut Context<Self>) {
        if self
            .rename_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            cx.emit(TopbarEvent::InlineRenameEnded);
        }
    }

    fn commit_inline_rename(&mut self, value: String, window: &Window, cx: &mut Context<Self>) {
        let Some(target) = self.rename_target.take() else {
            return;
        };

        self.release_rename_focus_if_focused(window, cx);

        // Submitting an empty custom title clears the override and restores harness auto titles.
        let trimmed = value.trim();
        let custom = (!trimmed.is_empty()).then_some(trimmed);

        let result = match target {
            InlineRenameTarget::Terminal(terminal_id) => self.store.update(cx, |store, cx| {
                store.rename_terminal(&terminal_id, custom, cx)
            }),
            InlineRenameTarget::Chat(chat_id) => self
                .store
                .update(cx, |store, cx| store.rename_chat(&chat_id, custom, cx)),
        };

        if let Err(err) = result {
            self.overlays
                .toast_err("Rename failed", Some(err.to_string().into()), cx);
        }

        cx.notify();
    }

    fn cancel_inline_rename(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.rename_target.take().is_some() {
            self.release_rename_focus_if_focused(window, cx);

            cx.notify();
        }
    }

    fn render_inline_rename_input(&self, id: &'static str, cx: &Context<Self>) -> impl IntoElement {
        let input = self.rename_input.clone();

        // Occlude the parent Drag hitbox so clicking, dragging, or double-clicking
        // inside the inline title input never falls through to window drag/maximize.
        // Offset left by the 6px chip padding so the title text stays in place when
        // switching between display and edit states while keeping `/` spacing balanced.
        div()
            .id(id)
            .debug_selector(move || id.to_string())
            .occlude()
            .min_w_0()
            .max_w_full()
            .ml(px(-6.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|this, _event, window, cx| {
                this.cancel_inline_rename(window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.cancel_inline_rename(window, cx);
                }
            }))
            .child(input)
    }

    fn prepare_chat_markdown_export_context(
        &self,
        chat_id: &ChatId,
        cx: &App,
    ) -> Result<(AppRuntime, ChatExportMetadata, Option<String>)> {
        let store = self.store.read(cx);

        let chat = store
            .chats()
            .iter()
            .find(|entry| &entry.chat_id == chat_id)
            .cloned()
            .context("Conversation not found")?;

        let workspace = store.workspace_by_id(&chat.workspace_id);

        let provider_name = store
            .provider_by_id(&chat.provider_id)
            .map(|provider| provider.name.clone());

        let meta = ChatExportMetadata {
            title: chat.title.clone(),
            workspace_name: workspace.map(|ws| ws.name.clone()),
            cwd: (!chat.cwd.trim().is_empty()).then(|| chat.cwd.clone()),
            provider_name,
            exported_at_ms: now_ms(),
        };

        let workspace_root = workspace.map(|ws| ws.root_path.clone());

        Ok((store.runtime().clone(), meta, workspace_root))
    }

    fn copy_chat_markdown(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let (bridge, meta, _) = match self.prepare_chat_markdown_export_context(chat_id, cx) {
            Ok(bundle) => bundle,
            Err(err) => {
                let title = tr!(cx, "chat.export_failed");

                self.overlays
                    .toast_err(title, Some(SharedString::from(err.to_string())), cx);

                return;
            }
        };

        let load_fut = bridge.load_full_transcript(chat_id, cx);
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |_this, cx| match load_fut.await {
            Ok(items) => {
                let markdown = cx
                    .background_spawn(async move { format_chat_as_markdown(&meta, &items) })
                    .await;

                cx.update(|cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(markdown));
                });

                let _ = overlays.update(cx, |overlays, cx| {
                    let title = tr!(cx, "chat.copied_markdown_toast");

                    overlays.push_toast(ToastTone::Success, title, None, cx);
                });
            }
            Err(err) => {
                let _ = overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        tr!(cx, "chat.export_failed"),
                        Some(SharedString::from(err.to_string())),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn export_chat_markdown(&mut self, chat_id: &ChatId, cx: &mut Context<Self>) {
        let (bridge, meta, workspace_root) =
            match self.prepare_chat_markdown_export_context(chat_id, cx) {
                Ok(bundle) => bundle,
                Err(err) => {
                    let title = tr!(cx, "chat.export_failed");

                    self.overlays
                        .toast_err(title, Some(SharedString::from(err.to_string())), cx);

                    return;
                }
            };

        let suggested_name = sanitize_export_filename(&meta.title);
        let load_fut = bridge.load_full_transcript(chat_id, cx);
        let overlays = self.overlays.downgrade();

        cx.spawn(async move |_this, cx| {
            let items = match load_fut.await {
                Ok(items) => items,
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "chat.export_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });

                    return;
                }
            };

            let (markdown, default_dir) = cx
                .background_spawn(async move {
                    let default_dir =
                        resolve_export_directory(workspace_root.as_deref(), meta.cwd.as_deref());

                    let markdown = format_chat_as_markdown(&meta, &items);

                    (markdown, default_dir)
                })
                .await;

            let path_rx =
                cx.update(|cx| cx.prompt_for_new_path(&default_dir, Some(&suggested_name)));

            let Ok(prompt_result) = path_rx.await else {
                return;
            };

            let target_path = match prompt_result {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "chat.export_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });

                    return;
                }
            };

            let write_path = target_path.clone();

            let write_result = cx
                .background_spawn(async move { fs::write(&write_path, markdown) })
                .await;

            match write_result {
                Ok(()) => {
                    let filename = target_path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&suggested_name)
                        .to_string();

                    let _ = overlays.update(cx, |overlays, cx| {
                        let title = tr!(cx, "chat.exported_markdown_toast", filename = filename);

                        overlays.push_toast(ToastTone::Success, title, None, cx);
                    });
                }
                Err(err) => {
                    let _ = overlays.update(cx, |overlays, cx| {
                        overlays.push_toast(
                            ToastTone::Error,
                            tr!(cx, "chat.export_failed"),
                            Some(SharedString::from(err.to_string())),
                            cx,
                        );
                    });
                }
            }
        })
        .detach();
    }
}

impl Render for TopbarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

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

        let has_right_toggle = slice.active_surface == ActiveSurface::Workspace
            && slice.chat_id.is_some()
            && !slice.active_chat_hibernated
            && slice.active_terminal.is_none();

        let outer_right_margin = if slice.active_surface == ActiveSurface::Workspace {
            INSET_MARGIN
        } else {
            0.0
        };

        let right_reserve_px = (topbar_right_cluster_reserve_px(has_right_toggle, window)
            - outer_right_margin)
            .max(0.0);

        let right_inset_target = if has_right_toggle && slice.active_chat_right_panel_open {
            px(4.0)
        } else {
            px(right_reserve_px)
        };

        let right_inset_playback = if self.animate_right_inset {
            SpringPlayback::Running
        } else {
            SpringPlayback::Completed
        };

        let mut main_controls = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if slice.active_surface == ActiveSurface::Workspace {
            if let Some(term) = &slice.active_terminal
                && !term.hibernated
            {
                let clear_id = term.id.clone();
                let restart_id = term.id.clone();
                let overlays_clear = self.overlays.clone();
                let overlays_restart = self.overlays.clone();
                let hover_bg = theme.bg_control;
                let fg = theme.fg_muted;
                let fg_hover = theme.fg_primary;
                let clear_tip = tr!(cx, "terminal.clear");
                let restart_tip = tr!(cx, "terminal.restart");

                main_controls = main_controls
                    .child(
                        div()
                            .id("topbar-terminal-clear")
                            .debug_selector(|| "topbar-terminal-clear".to_string())
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(28.0))
                            .rounded(px(7.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg).text_color(fg_hover))
                            .tooltip(tooltip_text(clear_tip))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_ev, _window, cx| {
                                cx.stop_propagation();

                                overlays_clear.update(cx, |overlays, cx| {
                                    overlays.request_terminal_clear(clear_id.clone(), cx);
                                });
                            })
                            .child(Icon::new(IconName::Trash).size(px(14.0)).color(fg)),
                    )
                    .child(
                        div()
                            .id("topbar-terminal-restart")
                            .debug_selector(|| "topbar-terminal-restart".to_string())
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(28.0))
                            .rounded(px(7.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg).text_color(fg_hover))
                            .tooltip(tooltip_text(restart_tip))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_ev, _window, cx| {
                                cx.stop_propagation();

                                overlays_restart.update(cx, |overlays, cx| {
                                    overlays.request_terminal_restart(restart_id.clone(), cx);
                                });
                            })
                            .child(Icon::new(IconName::RotateCcw).size(px(14.0)).color(fg)),
                    );
            } else if let Some(chat_id) = slice.chat_id.clone()
                && !slice.active_chat_hibernated
            {
                if let Some(bot_id) = slice.active_chat_bot_id.clone() {
                    let store_bot_panel = self.store.clone();
                    let chat_id_bot = chat_id.clone();
                    let hover_bg = theme.bg_control;
                    let bot_icon_color = theme.accent;
                    let bot_tip = tr!(cx, "bot.open_panel");

                    main_controls = main_controls.child(
                        div()
                            .id("topbar-open-bot-panel")
                            .debug_selector(|| "topbar-open-bot-panel".to_string())
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(28.0))
                            .rounded(px(7.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .tooltip(tooltip_text(bot_tip))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_ev, _window, cx| {
                                cx.stop_propagation();

                                store_bot_panel.update(cx, |store, cx| {
                                    store.open_bot_panel_tab(&chat_id_bot, bot_id.clone(), cx);
                                });
                            })
                            .child(
                                Icon::new(IconName::Bot)
                                    .size(px(15.0))
                                    .color(bot_icon_color),
                            ),
                    );
                }

                let store_drawer = self.store.clone();
                let drawer_open = slice.active_chat_drawer_open;
                let drawer_tip = tr!(cx, "terminal.toggle_drawer");
                let active_bg = theme.accent_soft;
                let hover_bg = theme.bg_control;

                let icon_color = if drawer_open {
                    theme.accent
                } else {
                    theme.fg_muted
                };

                main_controls = main_controls.child(
                    div()
                        .id("topbar-toggle-terminal-drawer")
                        .debug_selector(|| "topbar-toggle-terminal-drawer".to_string())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(28.0))
                        .rounded(px(7.0))
                        .cursor_pointer()
                        .bg(if drawer_open {
                            active_bg
                        } else {
                            theme.bg_frame.opacity(0.0)
                        })
                        .hover(move |s| s.bg(if drawer_open { active_bg } else { hover_bg }))
                        .tooltip(tooltip_for_action(
                            drawer_tip,
                            ACTION_TERMINAL_TOGGLE_DRAWER,
                        ))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_ev, _window, cx| {
                            cx.stop_propagation();

                            let _ = store_drawer
                                .update(cx, |store, cx| store.toggle_chat_drawer(&chat_id, cx));
                        })
                        .child(
                            Icon::new(IconName::PanelBottom)
                                .size(px(15.0))
                                .color(icon_color),
                        ),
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

        if cfg!(any(target_os = "macos", target_os = "windows")) {
            root = root.window_control_area(WindowControlArea::Drag);
        }

        root.child(left_spacer)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(breadcrumb)
                    .child(main_controls),
            )
            .child(right_spacer)
    }
}

impl TopbarView {
    fn render_breadcrumb(&self, slice: &TopbarSlice, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let mut container = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(px(8.0))
            .text_size(px(13.0))
            .line_height(px(18.0))
            .font_weight(FontWeight::NORMAL);

        if slice.active_surface != ActiveSurface::Workspace {
            let section_label = match slice.active_surface {
                ActiveSurface::Workspace => SharedString::new_static(""),
                ActiveSurface::Feed => tr!(cx, "nav.feed"),
                ActiveSurface::Gallery => tr!(cx, "nav.gallery"),
            };

            let store_home = self.store.clone();
            let fg_primary = theme.fg_primary;

            return container
                .child(
                    div()
                        .id("breadcrumb-root-app")
                        .cursor_pointer()
                        .text_color(theme.fg_muted)
                        .hover(move |style| style.text_color(fg_primary))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_event, _window, cx| {
                            store_home.update(cx, |store, cx| {
                                store.set_surface(ActiveSurface::Workspace, cx);
                            });
                        })
                        .child("NiuMaDev"),
                )
                .child(div().text_color(theme.fg_muted).child("/"))
                .child(div().text_color(theme.fg_primary).child(section_label));
        }

        let Some(ws_name) = slice.workspace_name.clone() else {
            return container.child(div().text_color(theme.fg_primary).child("NiuMaDev"));
        };

        let store_ws = self.store.clone();
        let ws_id = slice.workspace_id.clone();
        let fg_primary = theme.fg_primary;

        let has_active_tab = slice.chat_id.is_some() || slice.active_terminal.is_some();

        container = container.child(
            div()
                .id("breadcrumb-workspace")
                .flex_shrink_0()
                .cursor_pointer()
                .text_color(if has_active_tab {
                    theme.fg_muted
                } else {
                    theme.fg_primary
                })
                .hover(move |style| style.text_color(fg_primary))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_event, _window, cx| {
                    if let Some(id) = &ws_id {
                        store_ws.update(cx, |store, cx| {
                            store.select_workspace(id, cx);
                        });
                    }
                })
                .child(ws_name),
        );

        if let Some(term) = &slice.active_terminal {
            let term_title = slice
                .active_terminal_display_title
                .clone()
                .unwrap_or_else(|| tr!(cx, "terminal.default_title").to_string());

            let icon_name = terminal_profile_icon(slice.active_terminal_profile_icon);

            container =
                container.child(div().flex_shrink_0().text_color(theme.fg_muted).child("/"));

            if matches!(&self.rename_target, Some(InlineRenameTarget::Terminal(id)) if id == &term.id)
            {
                return container
                    .child(self.render_inline_rename_input("breadcrumb-terminal-rename", cx));
            }

            let term_id_rename = term.id.clone();
            let title_for_rename = term_title.clone();
            let hover_bg = theme.bg_control;

            let mut title_chip = div()
                .id("breadcrumb-terminal-title")
                .debug_selector(|| "breadcrumb-terminal-title".to_string())
                .occlude()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .max_w_full()
                .h(px(26.0))
                .ml(px(-6.0))
                .px(px(6.0))
                .rounded(px(6.0))
                .text_size(px(13.0))
                .line_height(px(18.0))
                .text_color(theme.fg_primary)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();

                        if event.click_count >= 2 {
                            this.begin_inline_rename(
                                InlineRenameTarget::Terminal(term_id_rename.clone()),
                                &title_for_rename,
                                window,
                                cx,
                            );
                        }
                    }),
                )
                .child(Icon::new(icon_name).size(px(13.5)).color(theme.fg_muted))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(term_title),
                );

            if term.hibernated {
                title_chip = title_chip
                    .child(Badge::new(tr!(cx, "terminal.hibernated_badge")).tone(UiTone::Neutral));
            } else if term.state == TerminalRuntimeState::Running {
                title_chip = title_chip.child(
                    Badge::new(format!("{}×{}", term.cols, term.rows)).tone(UiTone::Neutral),
                );

                if term.uses_conpty {
                    title_chip = title_chip.child(Badge::new("ConPTY").tone(UiTone::Neutral));
                }
            } else if term.state == TerminalRuntimeState::Spawning {
                title_chip = title_chip.child(
                    PromptCaretIndicator::new("topbar-term-spawning")
                        .size(px(13.0))
                        .color(theme.accent),
                );
            } else if let TerminalRuntimeState::Exited(code) = term.state {
                let label = match code {
                    Some(c) => tr!(cx, "terminal.exited_badge", code = c),
                    None => tr!(cx, "terminal.exited_unknown"),
                };

                title_chip = title_chip.child(Badge::new(label).tone(UiTone::Warn));
            }

            return container.child(title_chip);
        }

        let Some(chat_id) = slice.chat_id.clone() else {
            return container;
        };

        let raw_chat_title = slice.chat_title.as_deref().unwrap_or("");
        let chat_title = display_chat_title(raw_chat_title, cx);

        container = container.child(div().flex_shrink_0().text_color(theme.fg_muted).child("/"));

        if matches!(&self.rename_target, Some(InlineRenameTarget::Chat(id)) if id == &chat_id) {
            return container.child(self.render_inline_rename_input("breadcrumb-chat-rename", cx));
        }

        let title_for_rename = chat_title.to_string();
        let chat_id_for_rename = chat_id.clone();
        let hover_bg = theme.bg_control;

        container.child(
            div()
                .id("breadcrumb-chat-title")
                .debug_selector(|| "breadcrumb-chat-title".to_string())
                .occlude()
                .flex()
                .items_center()
                .min_w_0()
                .max_w_full()
                .h(px(26.0))
                .ml(px(-6.0))
                .px(px(6.0))
                .rounded(px(6.0))
                .text_size(px(13.0))
                .line_height(px(18.0))
                .text_color(theme.fg_primary)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();

                        if event.click_count >= 2 {
                            this.begin_inline_rename(
                                InlineRenameTarget::Chat(chat_id_for_rename.clone()),
                                &title_for_rename,
                                window,
                                cx,
                            );
                        }
                    }),
                )
                .child(
                    div()
                        .debug_selector(|| "breadcrumb-chat-title-text".to_string())
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(chat_title),
                ),
        )
    }
}

/// Floating top-left navigation cluster pinned over the left sidebar's titlebar spacer
/// (or the main header's animated left inset when the left sidebar is collapsed).
pub(crate) struct TopbarLeftCluster {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    can_go_back: bool,
    can_go_forward: bool,
    last_data_revision: u64,
    #[cfg(target_os = "macos")]
    is_fullscreen: bool,
    _subscriptions: Vec<Subscription>,
}

impl TopbarLeftCluster {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (can_go_back, can_go_forward, last_data_revision) = {
            let s = store.read(cx);
            let slice = s.topbar_slice();

            (slice.can_go_back, slice.can_go_forward, s.data_revision())
        };

        let store_sub = cx.observe(&store, |this, store, cx| {
            let s = store.read(cx);
            let data_rev = s.data_revision();

            if data_rev == this.last_data_revision {
                return;
            }

            this.last_data_revision = data_rev;

            let slice = s.topbar_slice();

            if this.can_go_back != slice.can_go_back || this.can_go_forward != slice.can_go_forward
            {
                this.can_go_back = slice.can_go_back;
                this.can_go_forward = slice.can_go_forward;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut subscriptions = vec![store_sub, theme_sub, locale_sub];

        #[cfg(not(target_os = "macos"))]
        let _ = window;

        #[cfg(target_os = "macos")]
        let is_fullscreen = {
            let is_fullscreen = window.is_fullscreen();

            let bounds_sub = cx.observe_window_bounds(window, |this, window, cx| {
                let next_fullscreen = window.is_fullscreen();

                if this.is_fullscreen != next_fullscreen {
                    this.is_fullscreen = next_fullscreen;

                    cx.notify();
                }
            });

            subscriptions.push(bounds_sub);

            is_fullscreen
        };

        Self {
            store,
            overlays,
            can_go_back,
            can_go_forward,
            last_data_revision,
            #[cfg(target_os = "macos")]
            is_fullscreen,
            _subscriptions: subscriptions,
        }
    }
}

impl Render for TopbarLeftCluster {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_macos_traffic_lights = cfg!(target_os = "macos") && !window.is_fullscreen();

        let left_inset = if show_macos_traffic_lights {
            px(MACOS_TITLEBAR_LEFT_INSET + 6.0)
        } else {
            px(12.0)
        };

        let store_sidebar = self.store.clone();
        let store_back = self.store.clone();
        let store_forward = self.store.clone();
        let overlays_search = self.overlays.clone();

        div()
            .debug_selector(|| "topbar-left-cluster".to_string())
            .flex()
            .items_center()
            .h_full()
            .pl(left_inset)
            .pr(px(8.0))
            .child(
                // Stop left mouse-down propagation on toolbar clusters so Windows HTCAPTION
                // dragging does not swallow button clicks inside the drag region.
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        IconButton::new("topbar-toggle-sidebar", IconName::PanelLeft)
                            .size(UiSize::Sm)
                            .ghost()
                            .tooltip(tooltip_for_action(
                                tr!(cx, "nav.toggle_sidebar"),
                                ACTION_NAV_TOGGLE_SIDEBAR,
                            ))
                            .on_click(move |_event, _window, cx| {
                                store_sidebar.update(cx, |store, cx| {
                                    store.toggle_sidebar(cx);
                                });
                            }),
                    )
                    .child(
                        IconButton::new("topbar-nav-back", IconName::ArrowLeft)
                            .size(UiSize::Sm)
                            .ghost()
                            .disabled(!self.can_go_back)
                            .tooltip(tooltip_for_action(tr!(cx, "nav.back"), ACTION_NAV_BACK))
                            .on_click(move |_event, _window, cx| {
                                store_back.update(cx, |store, cx| {
                                    store.go_back(cx);
                                });
                            }),
                    )
                    .child(
                        IconButton::new("topbar-nav-forward", IconName::ArrowRight)
                            .size(UiSize::Sm)
                            .ghost()
                            .disabled(!self.can_go_forward)
                            .tooltip(tooltip_for_action(
                                tr!(cx, "nav.forward"),
                                ACTION_NAV_FORWARD,
                            ))
                            .on_click(move |_event, _window, cx| {
                                store_forward.update(cx, |store, cx| {
                                    store.go_forward(cx);
                                });
                            }),
                    )
                    .child(
                        IconButton::new("topbar-quick-search", IconName::Search)
                            .size(UiSize::Sm)
                            .ghost()
                            .tooltip(tooltip_for_action(
                                tr!(cx, "nav.quick_search"),
                                ACTION_NAV_QUICK_SEARCH,
                            ))
                            .on_click(move |_event, _window, cx| {
                                overlays_search.update(cx, |overlays, cx| {
                                    overlays.open_quick_search(cx);
                                });
                            }),
                    ),
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RightClusterSlice {
    active_surface: ActiveSurface,
    chat_id: Option<ChatId>,
    chat_title: Option<String>,
    active_chat_hibernated: bool,
    has_active_terminal: bool,
    active_chat_right_panel_open: bool,
}

impl RightClusterSlice {
    fn from_topbar_slice(slice: &TopbarSlice) -> Self {
        Self {
            active_surface: slice.active_surface,
            chat_id: slice.chat_id.clone(),
            chat_title: slice.chat_title.clone(),
            active_chat_hibernated: slice.active_chat_hibernated,
            has_active_terminal: slice.active_terminal.is_some(),
            active_chat_right_panel_open: slice.active_chat_right_panel_open,
        }
    }
}

/// Floating top-right shell cluster pinned to the window's top-right edge, hosting the
/// right-sidebar toggle, overflow menu, and Windows native-styled caption controls.
pub(crate) struct TopbarRightCluster {
    store: Entity<AppState>,
    overlays: Entity<ShellOverlayState>,
    topbar: WeakEntity<TopbarView>,
    last_slice: RightClusterSlice,
    last_data_revision: u64,
    last_right_panel_revision: u64,
    #[cfg(target_os = "windows")]
    is_maximized: bool,
    #[cfg(target_os = "windows")]
    is_fullscreen: bool,
    #[cfg(target_os = "windows")]
    is_window_active: bool,
    #[cfg(target_os = "windows")]
    windows_caption_font: Option<&'static str>,
    _subscriptions: Vec<Subscription>,
}

impl TopbarRightCluster {
    pub fn new(
        store: Entity<AppState>,
        overlays: Entity<ShellOverlayState>,
        topbar: WeakEntity<TopbarView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (last_slice, last_data_revision, last_right_panel_revision) = {
            let s = store.read(cx);
            let slice = s.topbar_slice();

            (
                RightClusterSlice::from_topbar_slice(&slice),
                s.data_revision(),
                s.right_panel_revision(),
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

            let next = RightClusterSlice::from_topbar_slice(&s.topbar_slice());

            if this.last_slice != next {
                this.last_slice = next;

                cx.notify();
            }
        });

        let theme_sub = cx.observe_global::<Theme>(|_this, cx| cx.notify());
        let locale_sub = cx.observe_global::<UiLocale>(|_this, cx| cx.notify());

        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut subscriptions = vec![store_sub, theme_sub, locale_sub];

        #[cfg(not(target_os = "windows"))]
        let _ = window;

        #[cfg(target_os = "windows")]
        let (is_maximized, is_fullscreen, is_window_active, windows_caption_font) = {
            let is_maximized = window.is_maximized();
            let is_fullscreen = window.is_fullscreen();
            let is_window_active = window.is_window_active();
            let windows_caption_font = resolve_windows_caption_font(cx);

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

            (
                is_maximized,
                is_fullscreen,
                is_window_active,
                windows_caption_font,
            )
        };

        Self {
            store,
            overlays,
            topbar,
            last_slice,
            last_data_revision,
            last_right_panel_revision,
            #[cfg(target_os = "windows")]
            is_maximized,
            #[cfg(target_os = "windows")]
            is_fullscreen,
            #[cfg(target_os = "windows")]
            is_window_active,
            #[cfg(target_os = "windows")]
            windows_caption_font,
            _subscriptions: subscriptions,
        }
    }

    #[cfg(target_os = "windows")]
    fn render_windows_controls(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement {
        let maximize_kind = if window.is_maximized() {
            WindowsCaptionButtonType::Restore
        } else {
            WindowsCaptionButtonType::Maximize
        };

        let mut strip = div()
            .id("topbar-window-controls")
            .debug_selector(|| "topbar-window-controls".to_string())
            .flex()
            .items_stretch()
            .flex_shrink_0()
            .h_full();

        if let Some(font_family) = self.windows_caption_font {
            strip = strip.font_family(font_family);
        }

        strip
            .child(self.render_windows_caption_button(
                WindowsCaptionButtonType::Minimize,
                window,
                cx,
            ))
            .child(self.render_windows_caption_button(maximize_kind, window, cx))
            .child(self.render_windows_caption_button(WindowsCaptionButtonType::Close, window, cx))
    }

    #[cfg(target_os = "windows")]
    fn render_windows_caption_button(
        &self,
        ty: WindowsCaptionButtonType,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        let enabled = match ty {
            WindowsCaptionButtonType::Minimize => window.is_minimizable(),
            WindowsCaptionButtonType::Maximize | WindowsCaptionButtonType::Restore => {
                window.is_resizable()
            }
            WindowsCaptionButtonType::Close => true,
        };

        let base_fg = if !enabled {
            theme.fg_muted.opacity(0.45)
        } else if self.is_window_active {
            theme.fg_secondary
        } else {
            theme.fg_muted
        };

        let (hover_bg, hover_fg, active_bg, active_fg) = match ty {
            WindowsCaptionButtonType::Close => {
                let close_red: Hsla = Rgba {
                    r: 232.0 / 255.0,
                    g: 17.0 / 255.0,
                    b: 35.0 / 255.0,
                    a: 1.0,
                }
                .into();

                (
                    close_red,
                    gpui::white(),
                    close_red.opacity(0.85),
                    gpui::white().opacity(0.9),
                )
            }
            _ => (
                theme.bg_control_hover,
                theme.fg_primary,
                theme.bg_control_active,
                theme.fg_primary,
            ),
        };

        let group_name = ty.id();

        // Occlude the parent Drag hitbox so WM_NCHITTEST resolves HTMINBUTTON, HTMAXBUTTON
        // (including Windows 11 Snap Layouts), and HTCLOSE directly.
        let mut button = div()
            .id(ty.id())
            .group(group_name)
            .debug_selector(move || ty.debug_selector().to_string())
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .w(px(WINDOWS_CAPTION_BUTTON_WIDTH))
            .h_full()
            .text_size(px(10.0))
            .font_weight(FontWeight::NORMAL)
            .text_color(base_fg)
            .window_control_area(ty.control_area());

        if enabled {
            button = button
                .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                .active(move |style| style.bg(active_bg).text_color(active_fg));
        }

        if self.windows_caption_font.is_some() {
            button.child(ty.fluent_glyph())
        } else {
            let mut icon = svg()
                .path(ty.fallback_icon().path())
                .size(px(12.0))
                .flex_shrink_0()
                .text_color(base_fg);

            if enabled {
                icon = icon.group_hover(group_name, move |style| style.text_color(hover_fg));
            }

            button.child(icon)
        }
    }
}

impl Render for TopbarRightCluster {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let slice = self.last_slice.clone();

        #[cfg(target_os = "windows")]
        let show_windows_controls = !window.is_fullscreen();

        #[cfg(not(target_os = "windows"))]
        let show_windows_controls = {
            let _ = window;

            false
        };

        let right_padding = if show_windows_controls {
            px(8.0)
        } else {
            px(12.0)
        };

        let store_gallery = self.store.clone();
        let overlays_add_ws = self.overlays.clone();
        let overlays_settings = self.overlays.clone();
        let topbar_for_menu = self.topbar.clone();
        let menu_slice = slice.clone();

        let more_menu = PopoverMenu::new("topbar-more-menu")
            .attach(Anchor::BottomRight)
            .anchor(Anchor::TopRight)
            .offset(point(px(0.0), px(4.0)))
            .trigger(
                div()
                    .id("topbar-more-menu-trigger")
                    .debug_selector(|| "topbar-more-menu-trigger".to_string())
                    .child(
                        IconButton::new("topbar-more-menu-btn", IconName::EllipsisVertical)
                            .size(UiSize::Sm)
                            .ghost(),
                    ),
            )
            .items(move |_window, cx| {
                let mut items = Vec::new();

                if menu_slice.active_surface == ActiveSurface::Workspace
                    && let Some(chat_id) = menu_slice.chat_id.clone()
                {
                    let topbar_export = topbar_for_menu.clone();
                    let chat_for_export = chat_id.clone();

                    items.push(
                        ContextMenuItem::action(
                            tr!(cx, "chat.export_markdown"),
                            move |_window, cx| {
                                let _ = topbar_export.update(cx, |this, cx| {
                                    this.export_chat_markdown(&chat_for_export, cx);
                                });
                            },
                        )
                        .with_icon(IconName::FileText)
                        .with_debug_selector("topbar-export-md"),
                    );

                    let topbar_copy = topbar_for_menu.clone();
                    let chat_for_copy = chat_id.clone();

                    items.push(
                        ContextMenuItem::action(
                            tr!(cx, "chat.copy_markdown"),
                            move |_window, cx| {
                                let _ = topbar_copy.update(cx, |this, cx| {
                                    this.copy_chat_markdown(&chat_for_copy, cx);
                                });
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
                            let _ = topbar_rename.update(cx, |this, cx| {
                                this.begin_inline_rename(
                                    InlineRenameTarget::Chat(chat_id.clone()),
                                    &title_for_rename,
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
                    ContextMenuItem::action(tr!(cx, "nav.gallery"), move |_window, cx| {
                        store_gallery.update(cx, |store, cx| {
                            store.set_surface(ActiveSurface::Gallery, cx);
                        });
                    })
                    .with_icon(IconName::Palette),
                );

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

        let mut controls = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .pl(px(8.0))
            .pr(right_padding)
            .flex_shrink_0()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

        if slice.active_surface == ActiveSurface::Workspace
            && !slice.has_active_terminal
            && !slice.active_chat_hibernated
            && let Some(right_chat_id) = slice.chat_id
        {
            let store_right = self.store.clone();
            let right_open = slice.active_chat_right_panel_open;
            let right_tip = tr!(cx, "side_chat.toggle_panel");
            let active_bg = theme.accent_soft;
            let hover_bg = theme.bg_control;

            let right_icon_color = if right_open {
                theme.accent
            } else {
                theme.fg_muted
            };

            controls = controls.child(
                div()
                    .id("topbar-toggle-right-sidebar")
                    .debug_selector(|| "topbar-toggle-right-sidebar".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(28.0))
                    .rounded(px(7.0))
                    .cursor_pointer()
                    .bg(if right_open {
                        active_bg
                    } else {
                        theme.bg_frame.opacity(0.0)
                    })
                    .hover(move |s| s.bg(if right_open { active_bg } else { hover_bg }))
                    .tooltip(tooltip_for_action(
                        right_tip,
                        ACTION_NAV_TOGGLE_RIGHT_SIDEBAR,
                    ))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_ev, _window, cx| {
                        cx.stop_propagation();

                        store_right.update(cx, |store, cx| {
                            store.toggle_right_panel(&right_chat_id, cx);
                        });
                    })
                    .child(
                        Icon::new(IconName::PanelRight)
                            .size(px(15.0))
                            .color(right_icon_color),
                    ),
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

        #[cfg(target_os = "windows")]
        let root = if show_windows_controls {
            root.child(self.render_windows_controls(window, cx))
        } else {
            root
        };

        root
    }
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
enum WindowsCaptionButtonType {
    Minimize,
    Maximize,
    Restore,
    Close,
}

#[cfg(target_os = "windows")]
impl WindowsCaptionButtonType {
    fn id(self) -> &'static str {
        match self {
            Self::Minimize => "topbar-window-minimize",
            Self::Maximize => "topbar-window-maximize",
            Self::Restore => "topbar-window-restore",
            Self::Close => "topbar-window-close",
        }
    }

    fn debug_selector(self) -> &'static str {
        match self {
            Self::Minimize => "window-control-minimize",
            Self::Maximize => "window-control-maximize",
            Self::Restore => "window-control-restore",
            Self::Close => "window-control-close",
        }
    }

    fn control_area(self) -> WindowControlArea {
        match self {
            Self::Minimize => WindowControlArea::Min,
            Self::Maximize | Self::Restore => WindowControlArea::Max,
            Self::Close => WindowControlArea::Close,
        }
    }

    fn fluent_glyph(self) -> &'static str {
        match self {
            Self::Minimize => "\u{e921}",
            Self::Maximize => "\u{e922}",
            Self::Restore => "\u{e923}",
            Self::Close => "\u{e8bb}",
        }
    }

    fn fallback_icon(self) -> IconName {
        match self {
            Self::Minimize => IconName::Minus,
            Self::Maximize => IconName::Square,
            Self::Restore => IconName::Copy,
            Self::Close => IconName::X,
        }
    }
}

#[cfg(target_os = "windows")]
fn resolve_windows_caption_font(cx: &App) -> Option<&'static str> {
    if let Some(defaults) = cx
        .try_global::<PlatformFontDefaults>()
        .filter(|d| d.resolved)
    {
        return defaults.windows_caption_font;
    }

    let (Some(catalog), _) = system_font_catalog_snapshot(cx) else {
        return None;
    };

    WINDOWS_CAPTION_FONT_CANDIDATES
        .iter()
        .copied()
        .find(|candidate| catalog.contains_case_insensitive(candidate))
}

fn resolve_export_directory(workspace_root: Option<&str>, cwd: Option<&str>) -> PathBuf {
    for candidate in [workspace_root, cwd].into_iter().flatten() {
        let path = PathBuf::from(candidate);

        if path.is_dir() {
            return path;
        }
    }

    if let Some(home) = resolve_home_dir() {
        let desktop = home.join("Desktop");

        if desktop.is_dir() {
            return desktop;
        }

        if home.is_dir() {
            return home;
        }
    }

    env::temp_dir()
}
