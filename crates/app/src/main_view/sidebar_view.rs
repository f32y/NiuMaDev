//! Workspace-grouped sidebar pane with `+ New Chat`, collapsible `Workspaces`
//! section header, folder-based workspace rows, indented conversation rows with
//! hover actions and inline renaming, context menus, and Settings footer.

use std::cell::Cell;

use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, FontWeight, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div,
    hsla, linear_color_stop, linear_gradient, px, svg,
};
use nmt_protocol::chat::ChatPhase;
use nmt_protocol::id::{ChatId, WorkspaceId};
use nmt_protocol::workspace::WorkspaceConfig;
use nmt_ui::{
    ActiveTheme, AnimatedPresence, ContextMenu, ContextMenuItem, Icon, IconButton, IconName,
    OverlayMotion, Scrollbar, Spinner, TextInputEvent, TextInputView, Theme, ToastTone, UiLocale,
    UiSize, blend_hsla, hex_hsla, tooltip_text, tr,
};

use super::ShellOverlayState;
use crate::app_store::{
    ActiveSurface, AppStore, ChatSummary, SidebarSlice, display_chat_title, format_relative_time,
};
use crate::runtime_bridge::now_ms;

#[derive(Clone, Debug)]
enum SidebarContextMenu {
    Chat {
        chat_id: ChatId,
        display_title: String,
        hibernated: bool,
        position: Point<Pixels>,
    },
    Workspace {
        workspace_id: WorkspaceId,
        name: String,
        position: Point<Pixels>,
    },
}

struct SidebarRowPalette {
    hover_surface: Hsla,
    selected_surface: Hsla,
    selected_border: Hsla,
    action_hover_bg: Hsla,
}

fn sidebar_row_palette(theme: &Theme) -> SidebarRowPalette {
    if theme.is_dark() {
        SidebarRowPalette {
            hover_surface: blend_hsla(theme.bg_frame, hex_hsla(0xffffff), 0.048),
            selected_surface: blend_hsla(theme.bg_frame, hex_hsla(0xffffff), 0.085),
            selected_border: hsla(0.0, 0.0, 1.0, 0.065),
            action_hover_bg: hsla(0.0, 0.0, 1.0, 0.10),
        }
    } else {
        SidebarRowPalette {
            hover_surface: blend_hsla(theme.bg_frame, theme.fg_primary, 0.042),
            selected_surface: blend_hsla(theme.bg_frame, theme.fg_primary, 0.065),
            selected_border: theme.fg_primary.opacity(0.055),
            action_hover_bg: theme.fg_primary.opacity(0.08),
        }
    }
}

pub(crate) struct SidebarView {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    last_slice: SidebarSlice,
    scroll_handle: ScrollHandle,
    workspaces_section_collapsed: bool,
    editing_chat_id: Option<ChatId>,
    rename_input: Entity<TextInputView>,
    context_menu: AnimatedPresence<SidebarContextMenu>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl SidebarView {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_slice = store.read(cx).sidebar_slice();

        let rename_input = cx.new(|cx| {
            TextInputView::new(cx)
                .inline()
                .placeholder(tr!(cx, "chat.title_placeholder"))
        });

        let rename_focus = rename_input.read(cx).focus_handle(cx);

        let store_sub = cx.observe(&store, |this, store, cx| {
            let next = store.read(cx).sidebar_slice();

            if this.last_slice != next {
                if let Some(editing) = &this.editing_chat_id
                    && !next.chats.iter().any(|chat| &chat.chat_id == editing)
                {
                    this.editing_chat_id = None;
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
                    this.cancel_rename(window, cx);
                }
                TextInputEvent::Changed(_) => {}
            },
        );

        let rename_blur_sub = cx.on_blur(&rename_focus, window, |this, window, cx| {
            this.cancel_rename(window, cx);
        });

        Self {
            store,
            overlays,
            last_slice,
            scroll_handle: ScrollHandle::new(),
            workspaces_section_collapsed: false,
            editing_chat_id: None,
            rename_input,
            context_menu: AnimatedPresence::closed(),
            render_count: Cell::new(0),
            _subscriptions: vec![
                store_sub,
                theme_sub,
                locale_sub,
                rename_sub,
                rename_blur_sub,
            ],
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

    #[cfg(test)]
    pub(crate) fn is_renaming(&self) -> bool {
        self.editing_chat_id.is_some()
    }

    #[cfg(test)]
    pub(crate) fn is_workspaces_section_collapsed(&self) -> bool {
        self.workspaces_section_collapsed
    }

    fn open_workspace_menu_id(&self) -> Option<&WorkspaceId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Workspace { workspace_id, .. } => Some(workspace_id),
            SidebarContextMenu::Chat { .. } => None,
        }
    }

    fn open_chat_menu_id(&self) -> Option<&ChatId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Chat { chat_id, .. } => Some(chat_id),
            SidebarContextMenu::Workspace { .. } => None,
        }
    }

    fn start_rename(
        &mut self,
        chat_id: ChatId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu.close(
            OverlayMotion::POPOVER_EXIT_DURATION,
            |this| &mut this.context_menu,
            cx,
        );

        self.editing_chat_id = Some(chat_id);

        let title = current_title.to_string();

        self.rename_input.update(cx, |input, cx| {
            input.set_text(title, window, cx);
            input.select_all_text(window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn commit_inline_rename(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chat_id) = self.editing_chat_id.take() else {
            return;
        };

        if self
            .rename_input
            .read(cx)
            .focus_handle(cx)
            .is_focused(window)
        {
            window.blur(cx);
        }

        let trimmed = value.trim().to_string();

        if !trimmed.is_empty() {
            let result = self
                .store
                .update(cx, |store, cx| store.rename_chat(&chat_id, trimmed, cx));

            if let Err(err) = result {
                self.overlays.update(cx, |overlays, cx| {
                    overlays.push_toast(
                        ToastTone::Error,
                        "Rename failed",
                        Some(err.to_string().into()),
                        cx,
                    );
                });
            }
        }

        cx.notify();
    }

    fn cancel_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_chat_id.take().is_some() {
            if self
                .rename_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            {
                window.blur(cx);
            }

            cx.notify();
        }
    }

    fn create_chat_or_prompt_workspace(
        &self,
        workspace_id: Option<WorkspaceId>,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_add_workspace(cx);
            });

            return;
        }

        let result = self.store.update(cx, |store, cx| {
            store.create_chat(workspace_id, None, None, cx)
        });

        if let Err(err) = result {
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

    fn render_workspaces_section_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let section_group = SharedString::new_static("sidebar-workspaces-section");
        let collapsed = self.workspaces_section_collapsed;
        let overlays_add_ws = self.overlays.clone();
        let section_fg = theme.fg_primary.opacity(0.50);
        let section_hover_fg = theme.fg_secondary;

        let chevron = if collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };

        let mut chevron_icon = svg()
            .path(chevron.path())
            .size(px(12.0))
            .flex_shrink_0()
            .text_color(section_fg)
            .group_hover(section_group.clone(), move |style| {
                style.text_color(section_hover_fg).opacity(1.0)
            });

        if !collapsed {
            chevron_icon = chevron_icon.opacity(0.0);
        }

        div()
            .id("sidebar-workspaces-header")
            .debug_selector(|| "sidebar-workspaces-header".to_string())
            .group(section_group.clone())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .h(px(26.0))
            .mt(px(8.0))
            .mb(px(2.0))
            .pl(px(8.0))
            .pr(px(2.0))
            .child(
                div()
                    .id("sidebar-workspaces-toggle")
                    .debug_selector(|| "sidebar-workspaces-toggle".to_string())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .min_w_0()
                    .cursor_pointer()
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(section_fg)
                    .hover(move |style| style.text_color(section_hover_fg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _event, _window, cx| {
                            this.workspaces_section_collapsed = !this.workspaces_section_collapsed;

                            cx.notify();
                        }),
                    )
                    .child(tr!(cx, "workspace.heading"))
                    .child(chevron_icon),
            )
            .child(
                div()
                    .debug_selector(|| "sidebar-add-workspace".to_string())
                    .flex_shrink_0()
                    .child(
                        IconButton::new("sidebar-add-workspace", IconName::Plus)
                            .size(UiSize::Xs)
                            .ghost()
                            .tooltip(tooltip_text(tr!(cx, "workspace.add")))
                            .on_click(move |_event, _window, cx| {
                                overlays_add_ws.update(cx, |overlays, cx| {
                                    overlays.open_add_workspace(cx);
                                });
                            }),
                    ),
            )
    }

    fn render_workspace_group(
        &self,
        workspace: &WorkspaceConfig,
        chats: &[&ChatSummary],
        collapsed: bool,
        current_ms: u64,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let ws_group = SharedString::from(format!("ws-row-{}", workspace.id.as_str()));
        let ws_id_toggle = workspace.id.clone();
        let ws_id_new = workspace.id.clone();
        let ws_id_menu = workspace.id.clone();
        let ws_id_more = workspace.id.clone();
        let ws_name_menu = workspace.name.clone();
        let ws_name_more = workspace.name.clone();
        let store_toggle = self.store.clone();
        let is_ws_menu_open = self.open_workspace_menu_id() == Some(&workspace.id);
        let hover_surface = palette.hover_surface;
        let action_hover_bg = palette.action_hover_bg;
        let base_fg = theme.fg_muted;
        let hover_fg = theme.fg_secondary;
        let primary_fg = theme.fg_primary;

        let folder_icon = if collapsed {
            IconName::Folder
        } else {
            IconName::FolderOpen
        };

        // Keep row highlight active while the workspace menu is open so the fade mask
        // underneath the action strip blends seamlessly into the row background.
        let header_bg = if is_ws_menu_open {
            hover_surface
        } else {
            Hsla::transparent_black()
        };

        let actions_fade = linear_gradient(
            90.0,
            linear_color_stop(hover_surface.opacity(0.0), 0.0),
            linear_color_stop(hover_surface, 0.34),
        );

        let more_btn_group = SharedString::from(format!("ws-more-btn-{}", workspace.id.as_str()));
        let add_btn_group = SharedString::from(format!("ws-add-btn-{}", workspace.id.as_str()));

        let ws_header = div()
            .id(SharedString::from(format!(
                "ws-header-{}",
                workspace.id.as_str()
            )))
            .debug_selector({
                let ws_id = workspace.id.clone();

                move || format!("ws-header:{}", ws_id.as_str())
            })
            .group(ws_group.clone())
            .relative()
            .flex()
            .items_center()
            .w_full()
            .h(px(32.0))
            .rounded(px(8.0))
            .bg(header_bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_surface))
            .on_mouse_down(MouseButton::Left, move |_event, _window, cx| {
                store_toggle.update(cx, |store, cx| {
                    store.toggle_workspace_collapsed(&ws_id_toggle, cx);
                });
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();

                    this.context_menu.open(
                        SidebarContextMenu::Workspace {
                            workspace_id: ws_id_menu.clone(),
                            name: ws_name_menu.clone(),
                            position: event.position,
                        },
                        cx,
                    );
                }),
            )
            .child(
                div()
                    .debug_selector({
                        let ws_id = workspace.id.clone();

                        move || format!("ws-toggle:{}", ws_id.as_str())
                    })
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .pl(px(8.0))
                    .pr(px(8.0))
                    .child(
                        svg()
                            .path(folder_icon.path())
                            .size(px(16.0))
                            .flex_shrink_0()
                            .text_color(if is_ws_menu_open { hover_fg } else { base_fg })
                            .group_hover(ws_group.clone(), move |style| style.text_color(hover_fg)),
                    )
                    .child(
                        div()
                            .debug_selector({
                                let ws_id = workspace.id.clone();

                                move || format!("ws-name:{}", ws_id.as_str())
                            })
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(13.0))
                            .line_height(px(18.0))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(if is_ws_menu_open { hover_fg } else { base_fg })
                            .group_hover(ws_group.clone(), move |style| style.text_color(hover_fg))
                            .child(workspace.name.clone()),
                    ),
            )
            .child(
                // Stop left mouse-down propagation on the hover action strip instead of
                // occluding hitboxes so the parent row keeps `group_hover` active cleanly.
                div()
                    .debug_selector({
                        let ws_id = workspace.id.clone();

                        move || format!("ws-actions:{}", ws_id.as_str())
                    })
                    .absolute()
                    .right(px(4.0))
                    .top_0()
                    .bottom_0()
                    .flex()
                    .items_center()
                    .gap(px(2.0))
                    .pl(px(16.0))
                    .rounded_r(px(8.0))
                    .bg(actions_fade)
                    .opacity(if is_ws_menu_open { 1.0 } else { 0.0 })
                    .group_hover(ws_group, |style| style.opacity(1.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "ws-more-{}",
                                workspace.id.as_str()
                            )))
                            .debug_selector({
                                let ws_id = workspace.id.clone();

                                move || format!("ws-more:{}", ws_id.as_str())
                            })
                            .group(more_btn_group.clone())
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .hover(move |style| style.bg(action_hover_bg))
                            .tooltip(tooltip_text(tr!(cx, "nav.more_options")))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                                    cx.stop_propagation();

                                    this.context_menu.open(
                                        SidebarContextMenu::Workspace {
                                            workspace_id: ws_id_more.clone(),
                                            name: ws_name_more.clone(),
                                            position: event.position,
                                        },
                                        cx,
                                    );
                                }),
                            )
                            .child(
                                svg()
                                    .path(IconName::EllipsisVertical.path())
                                    .size(px(13.0))
                                    .flex_shrink_0()
                                    .text_color(base_fg)
                                    .group_hover(more_btn_group, move |style| {
                                        style.text_color(primary_fg)
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "ws-add-chat-{}",
                                workspace.id.as_str()
                            )))
                            .debug_selector({
                                let ws_id = workspace.id.clone();

                                move || format!("ws-add-chat:{}", ws_id.as_str())
                            })
                            .group(add_btn_group.clone())
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(22.0))
                            .rounded(px(6.0))
                            .cursor_pointer()
                            .hover(move |style| style.bg(action_hover_bg))
                            .tooltip(tooltip_text(tr!(cx, "nav.new_chat")))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _event, _window, cx| {
                                    cx.stop_propagation();

                                    this.create_chat_or_prompt_workspace(
                                        Some(ws_id_new.clone()),
                                        cx,
                                    );
                                }),
                            )
                            .child(
                                svg()
                                    .path(IconName::Plus.path())
                                    .size(px(14.0))
                                    .flex_shrink_0()
                                    .text_color(base_fg)
                                    .group_hover(add_btn_group, move |style| {
                                        style.text_color(primary_fg)
                                    }),
                            ),
                    ),
            );

        let mut group = div().flex().flex_col().gap(px(1.0)).child(ws_header);

        if collapsed {
            return group;
        }

        if chats.is_empty() {
            return group.child(
                div()
                    .debug_selector({
                        let ws_id = workspace.id.clone();

                        move || format!("ws-empty:{}", ws_id.as_str())
                    })
                    .pl(px(30.0))
                    .pr(px(8.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted.opacity(0.60))
                    .child(tr!(cx, "chat.none")),
            );
        }

        for chat in chats {
            group = group.child(self.render_chat_row(chat, current_ms, palette, cx));
        }

        group
    }

    fn render_chat_row(
        &self,
        chat: &ChatSummary,
        current_ms: u64,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        let is_selected = self.last_slice.active_surface == ActiveSurface::Workspace
            && self.last_slice.active_chat_id.as_ref() == Some(&chat.chat_id);

        let is_editing = self.editing_chat_id.as_ref() == Some(&chat.chat_id);

        if is_editing {
            return div()
                .id(SharedString::from(format!(
                    "chat-row-edit-{}",
                    chat.chat_id.as_str()
                )))
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-edit:{}", chat_id.as_str())
                })
                .flex()
                .items_center()
                .w_full()
                .h(px(32.0))
                .pl(px(23.0))
                .pr(px(8.0))
                .rounded(px(8.0))
                .bg(palette.selected_surface)
                .border_1()
                .border_color(palette.selected_border)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _event, window, cx| {
                    this.cancel_rename(window, cx);
                }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();

                        this.cancel_rename(window, cx);
                    }
                }))
                .child(self.rename_input.clone());
        }

        let is_chat_menu_open = self.open_chat_menu_id() == Some(&chat.chat_id);
        let row_group = SharedString::from(format!("chat-row-{}", chat.chat_id.as_str()));
        let hover_surface = palette.hover_surface;
        let selected_surface = palette.selected_surface;
        let action_hover_bg = palette.action_hover_bg;

        let (row_bg, row_border, action_surface) = if is_selected {
            (selected_surface, palette.selected_border, selected_surface)
        } else if is_chat_menu_open {
            (hover_surface, Hsla::transparent_black(), hover_surface)
        } else {
            (
                Hsla::transparent_black(),
                Hsla::transparent_black(),
                hover_surface,
            )
        };

        let title_fg = if is_selected || is_chat_menu_open {
            theme.fg_primary
        } else if chat.hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let hover_title_fg = theme.fg_primary;
        let base_action_fg = theme.fg_muted;
        let hover_action_fg = theme.fg_primary;
        let chat_id_select = chat.chat_id.clone();
        let chat_id_rename = chat.chat_id.clone();
        let chat_id_menu = chat.chat_id.clone();
        let chat_id_more = chat.chat_id.clone();
        let chat_id_delete = chat.chat_id.clone();
        let display_title = display_chat_title(&chat.title, cx);
        let title_for_rename = display_title.to_string();
        let title_for_menu = display_title.to_string();
        let title_for_more = display_title.to_string();
        let title_for_delete = display_title.to_string();
        let hibernated_for_menu = chat.hibernated;
        let hibernated_for_more = chat.hibernated;
        let store_select = self.store.clone();
        let relative = format_relative_time(chat.updated_at_ms, current_ms);

        let actions_fade = linear_gradient(
            90.0,
            linear_color_stop(action_surface.opacity(0.0), 0.0),
            linear_color_stop(action_surface, 0.34),
        );

        let delete_btn_group =
            SharedString::from(format!("chat-delete-btn-{}", chat.chat_id.as_str()));

        let more_btn_group = SharedString::from(format!("chat-more-btn-{}", chat.chat_id.as_str()));

        let mut row = div()
            .id(SharedString::from(format!(
                "chat-row-{}",
                chat.chat_id.as_str()
            )))
            .debug_selector({
                let chat_id = chat.chat_id.clone();

                move || format!("chat-row:{}", chat_id.as_str())
            })
            .group(row_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(32.0))
            .pl(px(29.0))
            .pr(px(8.0))
            .rounded(px(8.0))
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .cursor_pointer();

        if !is_selected {
            row = row.hover(move |style| style.bg(hover_surface));
        }

        row.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                if event.click_count >= 2 {
                    cx.stop_propagation();

                    this.start_rename(chat_id_rename.clone(), &title_for_rename, window, cx);

                    return;
                }

                store_select.update(cx, |store, cx| {
                    store.select_chat(&chat_id_select, cx);
                });
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                cx.stop_propagation();

                this.context_menu.open(
                    SidebarContextMenu::Chat {
                        chat_id: chat_id_menu.clone(),
                        display_title: title_for_menu.clone(),
                        hibernated: hibernated_for_menu,
                        position: event.position,
                    },
                    cx,
                );
            }),
        )
        .child(
            div()
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-title:{}", chat_id.as_str())
                })
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(13.0))
                .line_height(px(18.0))
                .font_weight(if is_selected {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(title_fg)
                .group_hover(row_group.clone(), move |style| {
                    style.text_color(hover_title_fg)
                })
                .child(display_title),
        )
        .child(
            div()
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-status:{}", chat_id.as_str())
                })
                .flex()
                .items_center()
                .justify_end()
                .flex_shrink_0()
                .opacity(if is_chat_menu_open { 0.0 } else { 1.0 })
                .group_hover(row_group.clone(), |style| style.opacity(0.0))
                .child(render_chat_trailing_status(chat, relative, cx)),
        )
        .child(
            div()
                .debug_selector({
                    let chat_id = chat.chat_id.clone();

                    move || format!("chat-row-actions:{}", chat_id.as_str())
                })
                .absolute()
                .right(px(4.0))
                .top_0()
                .bottom_0()
                .flex()
                .items_center()
                .gap(px(2.0))
                .pl(px(18.0))
                .rounded_r(px(7.0))
                .bg(actions_fade)
                .opacity(if is_chat_menu_open { 1.0 } else { 0.0 })
                .group_hover(row_group, |style| style.opacity(1.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "chat-row-delete-{}",
                            chat.chat_id.as_str()
                        )))
                        .debug_selector({
                            let chat_id = chat.chat_id.clone();

                            move || format!("chat-row-delete:{}", chat_id.as_str())
                        })
                        .group(delete_btn_group.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(move |style| style.bg(action_hover_bg))
                        .tooltip(tooltip_text(tr!(cx, "chat.delete")))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _event, _window, cx| {
                                cx.stop_propagation();

                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.confirm_delete_chat(
                                        chat_id_delete.clone(),
                                        title_for_delete.clone(),
                                        cx,
                                    );
                                });
                            }),
                        )
                        .child(
                            svg()
                                .path(IconName::Trash.path())
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(base_action_fg)
                                .group_hover(delete_btn_group, move |style| {
                                    style.text_color(hover_action_fg)
                                }),
                        ),
                )
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "chat-row-more-{}",
                            chat.chat_id.as_str()
                        )))
                        .debug_selector({
                            let chat_id = chat.chat_id.clone();

                            move || format!("chat-row-more:{}", chat_id.as_str())
                        })
                        .group(more_btn_group.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(move |style| style.bg(action_hover_bg))
                        .tooltip(tooltip_text(tr!(cx, "nav.more_options")))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();

                                this.context_menu.open(
                                    SidebarContextMenu::Chat {
                                        chat_id: chat_id_more.clone(),
                                        display_title: title_for_more.clone(),
                                        hibernated: hibernated_for_more,
                                        position: event.position,
                                    },
                                    cx,
                                );
                            }),
                        )
                        .child(
                            svg()
                                .path(IconName::EllipsisVertical.path())
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(base_action_fg)
                                .group_hover(more_btn_group, move |style| {
                                    style.text_color(hover_action_fg)
                                }),
                        ),
                ),
        )
    }

    fn render_context_menu(&self, cx: &Context<Self>) -> Option<ContextMenu> {
        let (menu, is_open) = self.context_menu.current()?;
        let this_dismiss = cx.entity().clone();

        match menu {
            SidebarContextMenu::Chat {
                chat_id,
                display_title,
                hibernated,
                position,
            } => {
                let this_rename = cx.entity().clone();
                let this_fork = cx.entity().clone();
                let this_hib = cx.entity().clone();
                let this_del = cx.entity().clone();

                let chat_id_rename = chat_id.clone();
                let title_rename = display_title.clone();
                let chat_id_fork = chat_id.clone();
                let chat_id_hib = chat_id.clone();
                let chat_id_del = chat_id.clone();
                let title_del = display_title.clone();
                let is_hibernated = *hibernated;

                let hib_label = if is_hibernated {
                    tr!(cx, "chat.resume")
                } else {
                    tr!(cx, "chat.hibernate")
                };

                let hib_icon = if is_hibernated {
                    IconName::Play
                } else {
                    IconName::Moon
                };

                let items = vec![
                    ContextMenuItem::action(tr!(cx, "chat.rename"), move |window, cx| {
                        this_rename.update(cx, |this, cx| {
                            this.start_rename(chat_id_rename.clone(), &title_rename, window, cx);
                        });
                    })
                    .with_icon(IconName::Pencil)
                    .with_debug_selector("sidebar-chat-menu-rename"),
                    ContextMenuItem::action(tr!(cx, "chat.fork"), move |_window, cx| {
                        this_fork.update(cx, |this, cx| {
                            let result = this
                                .store
                                .update(cx, |store, cx| store.fork_chat(&chat_id_fork, cx));

                            if let Err(err) = result {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.push_toast(
                                        ToastTone::Error,
                                        "Fork failed",
                                        Some(err.to_string().into()),
                                        cx,
                                    );
                                });
                            }
                        });
                    })
                    .with_icon(IconName::GitFork),
                    ContextMenuItem::action(hib_label, move |_window, cx| {
                        this_hib.update(cx, |this, cx| {
                            this.store.update(cx, |store, cx| {
                                if is_hibernated {
                                    store.resume_chat(&chat_id_hib, cx);
                                } else {
                                    store.hibernate_chat(&chat_id_hib, cx);
                                }
                            });
                        });
                    })
                    .with_icon(hib_icon),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(tr!(cx, "chat.delete"), move |_window, cx| {
                        this_del.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.confirm_delete_chat(
                                    chat_id_del.clone(),
                                    title_del.clone(),
                                    cx,
                                );
                            });
                        });
                    })
                    .with_icon(IconName::Trash)
                    .danger(),
                ];

                Some(
                    ContextMenu::new("sidebar-chat-context-menu", *position, items)
                        .open(is_open)
                        .on_dismiss(move |_window, cx| {
                            this_dismiss.update(cx, |this, cx| {
                                this.context_menu.close(
                                    OverlayMotion::POPOVER_EXIT_DURATION,
                                    |this| &mut this.context_menu,
                                    cx,
                                );
                            });
                        }),
                )
            }
            SidebarContextMenu::Workspace {
                workspace_id,
                name,
                position,
            } => {
                let this_new = cx.entity().clone();
                let this_del = cx.entity().clone();
                let ws_id_new = workspace_id.clone();
                let ws_id_del = workspace_id.clone();
                let ws_name_del = name.clone();

                let items = vec![
                    ContextMenuItem::action(tr!(cx, "nav.new_chat"), move |_window, cx| {
                        this_new.update(cx, |this, cx| {
                            this.create_chat_or_prompt_workspace(Some(ws_id_new.clone()), cx);
                        });
                    })
                    .with_icon(IconName::Plus)
                    .with_debug_selector("sidebar-ws-menu-new-chat"),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(tr!(cx, "common.delete"), move |_window, cx| {
                        this_del.update(cx, |this, cx| {
                            this.overlays.update(cx, |overlays, cx| {
                                overlays.confirm_delete_workspace(
                                    ws_id_del.clone(),
                                    ws_name_del.clone(),
                                    cx,
                                );
                            });
                        });
                    })
                    .with_icon(IconName::Trash)
                    .danger(),
                ];

                Some(
                    ContextMenu::new("sidebar-ws-context-menu", *position, items)
                        .open(is_open)
                        .on_dismiss(move |_window, cx| {
                            this_dismiss.update(cx, |this, cx| {
                                this.context_menu.close(
                                    OverlayMotion::POPOVER_EXIT_DURATION,
                                    |this| &mut this.context_menu,
                                    cx,
                                );
                            });
                        }),
                )
            }
        }
    }
}

impl Render for SidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();
        let palette = sidebar_row_palette(theme);
        let hover_surface = palette.hover_surface;
        let current_ms = now_ms();
        let overlays_settings = self.overlays.clone();

        let new_chat_bg = if theme.is_dark() {
            theme.bg_control
        } else {
            theme.bg_panel
        };

        let new_chat_hover_bg = if theme.is_dark() {
            theme.bg_control_hover
        } else {
            palette.hover_surface
        };

        let mut list_content = div().flex().flex_col().gap(px(6.0)).pb(px(12.0));

        if !self.workspaces_section_collapsed {
            if self.last_slice.workspaces.is_empty() {
                list_content = list_content.child(
                    div()
                        .px(px(8.0))
                        .py(px(6.0))
                        .text_size(px(12.0))
                        .text_color(theme.fg_muted.opacity(0.65))
                        .child(tr!(cx, "settings.workspaces_empty")),
                );
            } else {
                for workspace in &self.last_slice.workspaces {
                    let collapsed = self
                        .last_slice
                        .collapsed_workspaces
                        .iter()
                        .any(|id| id == &workspace.id);

                    let ws_chats: Vec<&ChatSummary> = self
                        .last_slice
                        .chats
                        .iter()
                        .filter(|chat| chat.workspace_id == workspace.id)
                        .collect();

                    list_content = list_content.child(self.render_workspace_group(
                        workspace, &ws_chats, collapsed, current_ms, &palette, cx,
                    ));
                }
            }
        }

        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .px(px(8.0))
            .pb(px(8.0))
            .bg(theme.bg_frame)
            .child(
                div().pb(px(10.0)).child(
                    div()
                        .id("sidebar-new-chat")
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .w_full()
                        .h(px(32.0))
                        .px(px(10.0))
                        .rounded(px(8.0))
                        .bg(new_chat_bg)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .shadow(theme.shadow_button.clone())
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.fg_primary)
                        .cursor_pointer()
                        .hover(move |style| style.bg(new_chat_hover_bg))
                        .on_click(cx.listener(|this, _event, _window, cx| {
                            this.create_chat_or_prompt_workspace(None, cx);
                        }))
                        .child(
                            Icon::new(IconName::Plus)
                                .size(px(15.0))
                                .color(theme.fg_primary),
                        )
                        .child(tr!(cx, "nav.new_chat")),
                ),
            )
            .child(div().mx(px(2.0)).h(px(1.0)).bg(theme.border_subtle))
            .child(self.render_workspaces_section_header(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("sidebar-workspace-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(list_content),
                    )
                    .child(Scrollbar::vertical(self.scroll_handle.clone())),
            )
            .child(div().mx(px(2.0)).h(px(1.0)).bg(theme.border_subtle))
            .child(
                div().pt(px(6.0)).child(
                    div()
                        .id("nav-settings")
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .w_full()
                        .h(px(32.0))
                        .px(px(8.0))
                        .rounded(px(8.0))
                        .bg(Hsla::transparent_black())
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover_surface))
                        .on_click(move |_event, _window, cx| {
                            overlays_settings.update(cx, |overlays, cx| {
                                overlays.open_settings(cx);
                            });
                        })
                        .child(
                            Icon::new(IconName::Settings)
                                .size(px(15.0))
                                .color(theme.fg_muted),
                        )
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::NORMAL)
                                .text_color(theme.fg_secondary)
                                .child(tr!(cx, "nav.settings")),
                        ),
                ),
            );

        if let Some(menu) = self.render_context_menu(cx) {
            root = root.child(menu);
        }

        root
    }
}

fn render_chat_trailing_status(
    chat: &ChatSummary,
    relative_time: String,
    cx: &Context<SidebarView>,
) -> AnyElement {
    let theme = cx.theme();

    if chat.hibernated {
        return Icon::new(IconName::Moon)
            .size(px(13.0))
            .color(theme.fg_muted.opacity(0.70))
            .into_any_element();
    }

    match chat.phase {
        ChatPhase::Starting
        | ChatPhase::Replaying
        | ChatPhase::Prompting
        | ChatPhase::Cancelling => Spinner::new()
            .size(px(14.0))
            .color(theme.fg_muted)
            .into_any_element(),
        ChatPhase::AwaitingPermission => Icon::new(IconName::Bell)
            .size(px(14.0))
            .color(theme.warn)
            .into_any_element(),
        ChatPhase::AuthRequired => Icon::new(IconName::Lock)
            .size(px(14.0))
            .color(theme.warn)
            .into_any_element(),
        ChatPhase::Error => Icon::new(IconName::CircleAlert)
            .size(px(14.0))
            .color(theme.danger)
            .into_any_element(),
        ChatPhase::Idle | ChatPhase::Ready | ChatPhase::Closed => div()
            .text_size(px(11.5))
            .text_color(theme.fg_muted.opacity(0.75))
            .child(relative_time)
            .into_any_element(),
    }
}
