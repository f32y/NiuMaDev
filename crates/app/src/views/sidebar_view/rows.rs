//! Workspace group headers, chat/terminal tab rows, drag-and-drop reordering, and status badges.

use gpui::{
    AnyElement, AppContext, Context, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, linear_color_stop, linear_gradient, point, px,
    svg,
};
use nmd_base::id::WorkspaceId;
use nmd_chat_ui::{AgentStatusIcon, AgentVisualStatus, resolve_agent_visual_status};
use nmd_i18n::tr;
use nmd_protocol::chat::ChatPhase;
use nmd_storage::records::WorkspaceConfig;
use nmd_terminal::find_terminal_profile;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{
    ActiveTheme, CollapsibleReveal, Icon, IconName, MenuTrigger, PromptCaretIndicator, tooltip_text,
};

use super::super::settings_helpers::OverlayToastExt;
use super::{
    DraggedPillIcon, DraggedSidebarPillPreview, DraggedWorkspace, DraggedWorkspaceTab,
    SidebarContextMenu, SidebarInlineEdit, SidebarMenuAnchor, SidebarRowPalette, SidebarView,
    WORKSPACE_TAB_BODY_INDENT, workspace_disclosure_key,
};
use crate::app_state::{
    ActiveSurface, ChatSummary, ResolvedTabSlot, TerminalRuntimeState, TerminalSummary,
    WorkspaceTabRef, display_chat_title, format_relative_time, is_chat_busy,
    terminal_display_title,
};
use crate::utils::resolve_provider_logo;

impl SidebarView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_workspace_group(
        &self,
        workspace: &WorkspaceConfig,
        ws_index: usize,
        tabs: &[ResolvedTabSlot],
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
        let ws_root_menu = workspace.root_path.clone();
        let ws_root_more = workspace.root_path.clone();
        let store_toggle = self.store.clone();
        let is_ws_more_open = self.open_workspace_menu_id() == Some(&workspace.id);
        let is_new_tab_open = self.open_new_tab_menu_id() == Some(&workspace.id);
        let is_ws_menu_open = is_ws_more_open || is_new_tab_open;

        let is_editing_ws = self.editing_target.as_ref()
            == Some(&SidebarInlineEdit::Workspace(workspace.id.clone()));
        let hover_surface = palette.hover_surface;
        let action_hover_bg = palette.action_hover_bg;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;
        let base_fg = theme.fg_muted;
        let hover_fg = theme.fg_secondary;
        let primary_fg = theme.fg_primary;

        let is_temporary = workspace.temporary;

        let folder_icon = match (is_temporary, collapsed) {
            (true, true) => IconName::FolderClock,
            (true, false) => IconName::FolderOpenClock,
            (false, true) => IconName::Folder,
            (false, false) => IconName::FolderOpen,
        };

        let ws_header = if is_editing_ws {
            div()
                .id(SharedString::from(format!(
                    "ws-header-edit-{}",
                    workspace.id.as_str()
                )))
                .debug_selector({
                    let ws_id = workspace.id.clone();
                    move || format!("ws-header-edit:{}", ws_id.as_str())
                })
                .flex()
                .items_center()
                .w_full()
                .h(px(32.0))
                .pl(px(7.0))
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
                .child(
                    svg()
                        .path(folder_icon.path())
                        .size(px(16.0))
                        .flex_shrink_0()
                        .text_color(hover_fg),
                )
                .child(div().flex_1().min_w_0().child(self.rename_input.clone()))
                .into_any_element()
        } else {
            // Keep row highlight active while a workspace menu is open so the fade mask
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

            let more_btn_group =
                SharedString::from(format!("ws-more-btn-{}", workspace.id.as_str()));
            let add_btn_group = SharedString::from(format!("ws-add-btn-{}", workspace.id.as_str()));

            let this_ws_more = cx.entity().clone();
            let this_ws_new_tab = cx.entity().clone();

            let ws_more_btn = MenuTrigger::new(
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
                    .child(
                        svg()
                            .path(IconName::EllipsisVertical.path())
                            .size(px(13.0))
                            .flex_shrink_0()
                            .text_color(base_fg)
                            .group_hover(more_btn_group, move |style| style.text_color(primary_fg)),
                    ),
            )
            .open(is_ws_more_open)
            .on_open(move |bounds, _window, cx| {
                let ws_id = ws_id_more.clone();
                let ws_name = ws_name_more.clone();
                let ws_root = ws_root_more.clone();

                this_ws_more.update(cx, |this, cx| {
                    this.context_menu.open(
                        SidebarContextMenu::Workspace {
                            workspace_id: ws_id,
                            name: ws_name,
                            root_path: ws_root,
                            anchor: SidebarMenuAnchor::Button(bounds),
                        },
                        cx,
                    );
                });
            });

            let ws_add_btn = MenuTrigger::new(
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
                    .child(
                        svg()
                            .path(IconName::Plus.path())
                            .size(px(14.0))
                            .flex_shrink_0()
                            .text_color(base_fg)
                            .group_hover(add_btn_group, move |style| style.text_color(primary_fg)),
                    ),
            )
            .open(is_new_tab_open)
            .on_open(move |bounds, _window, cx| {
                let ws_id = ws_id_new.clone();

                this_ws_new_tab.update(cx, |this, cx| {
                    this.context_menu.open(
                        SidebarContextMenu::NewTab {
                            workspace_id: ws_id,
                            anchor: SidebarMenuAnchor::Button(bounds),
                        },
                        cx,
                    );
                });
            });

            let ws_pinned = workspace.pinned;

            let drag_payload = DraggedWorkspace {
                workspace_id: workspace.id.clone(),
                name: workspace.name.clone(),
                index: ws_index,
                pinned: ws_pinned,
            };

            let ws_id_can_drop = workspace.id.clone();
            let ws_id_drag_over = workspace.id.clone();
            let ws_id_on_drop = workspace.id.clone();

            let temp_badge_bg = theme.bg_control;
            let temp_badge_border = theme.border_subtle;
            let temp_badge_fg = theme.fg_muted;
            let temp_tooltip = tr!(cx, "workspace.temporary_tooltip");

            let mut ws_label_row = div()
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
                );

            if ws_pinned {
                ws_label_row = ws_label_row.child(
                    div()
                        .debug_selector({
                            let ws_id = workspace.id.clone();
                            move || format!("ws-pin-badge:{}", ws_id.as_str())
                        })
                        .flex()
                        .items_center()
                        .flex_shrink_0()
                        .child(
                            svg()
                                .path(IconName::Pin.path())
                                .size(px(12.0))
                                .flex_shrink_0()
                                .text_color(if is_ws_menu_open { hover_fg } else { base_fg })
                                .group_hover(ws_group.clone(), move |style| {
                                    style.text_color(hover_fg)
                                }),
                        ),
                );
            }

            if is_temporary {
                ws_label_row = ws_label_row.child(
                    div()
                        .debug_selector({
                            let ws_id = workspace.id.clone();
                            move || format!("ws-temp-badge:{}", ws_id.as_str())
                        })
                        .flex_shrink_0()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded_full()
                        .bg(temp_badge_bg)
                        .border_1()
                        .border_color(temp_badge_border)
                        .text_size(px(10.0))
                        .line_height(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(temp_badge_fg)
                        .child(tr!(cx, "workspace.temporary_badge")),
                );
            }

            let mut header_row = div()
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
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.prevent_default();
                })
                .on_click(move |_event, _window, cx| {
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
                                root_path: ws_root_menu.clone(),
                                anchor: SidebarMenuAnchor::Cursor(
                                    event.position + point(px(2.0), px(2.0)),
                                ),
                            },
                            cx,
                        );
                    }),
                )
                .on_drag(drag_payload, |dragged, offset, _window, cx| {
                    cx.new(|_| DraggedSidebarPillPreview {
                        title: dragged.name.clone(),
                        icon: DraggedPillIcon::Folder,
                        max_width: None,
                        cursor_offset: offset,
                    })
                })
                .can_drop(move |value, _window, _cx| {
                    value
                        .downcast_ref::<DraggedWorkspace>()
                        .is_some_and(|item| {
                            item.workspace_id != ws_id_can_drop && item.pinned == ws_pinned
                        })
                })
                .drag_over::<DraggedWorkspace>(move |style, dragged, _window, _cx| {
                    if dragged.workspace_id == ws_id_drag_over || dragged.pinned != ws_pinned {
                        return style;
                    }

                    let highlighted = style.bg(drop_bg);

                    if dragged.index < ws_index {
                        highlighted.border_b_2().border_color(drop_border)
                    } else {
                        highlighted.border_t_2().border_color(drop_border)
                    }
                })
                .on_drop(
                    cx.listener(move |this, dragged: &DraggedWorkspace, _window, cx| {
                        if dragged.workspace_id != ws_id_on_drop && dragged.pinned == ws_pinned {
                            let result = this.store.update(cx, |store, cx| {
                                store.reorder_workspace(&dragged.workspace_id, &ws_id_on_drop, cx)
                            });

                            if let Err(err) = result {
                                this.overlays.toast_err(
                                    "Reorder failed",
                                    Some(err.to_string().into()),
                                    cx,
                                );
                            }
                        }
                    }),
                )
                .child(ws_label_row)
                .child(
                    // Stop left mouse-down and click propagation on the hover action strip
                    // instead of occluding hitboxes so the parent row keeps `group_hover` active.
                    div()
                        .id(SharedString::from(format!(
                            "ws-actions-{}",
                            workspace.id.as_str()
                        )))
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
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(ws_more_btn)
                        .child(ws_add_btn),
                );

            if is_temporary {
                header_row = header_row.tooltip(tooltip_text(temp_tooltip));
            }

            header_row.into_any_element()
        };

        let ws_key = workspace_disclosure_key(&workspace.id);
        let is_open = self.disclosures.is_open(&ws_key);
        let is_mounted = self.disclosures.is_mounted(&ws_key);
        let initial_open = self.disclosures.initial_open(&ws_key);
        let mut group = div().flex().flex_col().child(ws_header);

        if !is_mounted {
            return group;
        }

        // Put the 1px spacing inside the collapsible body so collapsing to 0px and unmounting
        // produces zero vertical jump for sibling workspaces below.
        let mut body = div()
            .relative()
            .flex()
            .flex_col()
            .gap(px(1.0))
            .pt(px(1.0))
            .pl(px(WORKSPACE_TAB_BODY_INDENT))
            .w_full();

        if tabs.is_empty() {
            body = body.child(
                div()
                    .debug_selector({
                        let ws_id = workspace.id.clone();
                        move || format!("ws-empty:{}", ws_id.as_str())
                    })
                    .pl(px(10.0))
                    .pr(px(8.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(theme.fg_muted.opacity(0.60))
                    .child(tr!(cx, "chat.none")),
            );
        } else {
            for (tab_index, &tab) in tabs.iter().enumerate() {
                match tab {
                    ResolvedTabSlot::Chat(chat_idx) => {
                        if let Some(chat) = self.last_slice.chats.get(chat_idx) {
                            body = body.child(
                                self.render_chat_row(chat, tab_index, current_ms, palette, cx),
                            );
                        }
                    }
                    ResolvedTabSlot::Terminal(term_idx) => {
                        if let Some(term) = self.last_slice.terminals.get(term_idx) {
                            body =
                                body.child(self.render_terminal_row(term, tab_index, palette, cx));
                        }
                    }
                }
            }
        }

        if !is_open {
            body = body.child(div().absolute().inset_0().occlude());
        }

        let reveal_selector_ws_id = workspace.id.clone();

        group = group.child(
            div()
                .w_full()
                .debug_selector(move || {
                    format!("ws-body-reveal:{}", reveal_selector_ws_id.as_str())
                })
                .child(
                    CollapsibleReveal::new(
                        SharedString::from(format!("ws-body-reveal-{}", workspace.id.as_str())),
                        is_open,
                        body,
                    )
                    .initial_open(initial_open),
                ),
        );

        group
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_tab_row(
        &self,
        kind_prefix: &'static str,
        raw_id: String,
        workspace_id: WorkspaceId,
        tab_ref: WorkspaceTabRef,
        tab_index: usize,
        is_selected: bool,
        is_editing: bool,
        is_menu_open: bool,
        drag_payload: DraggedWorkspaceTab,
        title_cluster: AnyElement,
        trailing_status: Option<AnyElement>,
        action_slug: &'static str,
        action_icon: IconName,
        action_tooltip: SharedString,
        on_left_down: impl Fn(&mut Self, &MouseDownEvent, &mut Window, &mut Context<Self>) + 'static,
        on_right_down: impl Fn(&mut Self, &MouseDownEvent, &mut Window, &mut Context<Self>) + 'static,
        on_action: impl Fn(&mut Self, &MouseDownEvent, &mut Window, &mut Context<Self>) + 'static,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> AnyElement {
        if is_editing {
            let edit_id = SharedString::from(format!("{kind_prefix}-row-edit-{raw_id}"));
            let edit_dbg = format!("{kind_prefix}-row-edit:{raw_id}");

            return div()
                .id(edit_id)
                .debug_selector(move || edit_dbg.clone())
                .flex()
                .items_center()
                .w_full()
                .h(px(32.0))
                .pl(px(3.0))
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
                .child(self.rename_input.clone())
                .into_any_element();
        }

        let theme = cx.theme();
        let row_group = SharedString::from(format!("{kind_prefix}-row-{raw_id}"));
        let hover_surface = palette.hover_surface;
        let selected_surface = palette.selected_surface;
        let action_hover_bg = palette.action_hover_bg;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;

        let (row_bg, row_border, action_surface) = if is_selected {
            (selected_surface, palette.selected_border, selected_surface)
        } else if is_menu_open {
            (hover_surface, Hsla::transparent_black(), hover_surface)
        } else {
            (
                Hsla::transparent_black(),
                Hsla::transparent_black(),
                hover_surface,
            )
        };

        let base_action_fg = theme.fg_muted;
        let hover_action_fg = theme.fg_primary;

        let actions_fade = linear_gradient(
            90.0,
            linear_color_stop(action_surface.opacity(0.0), 0.0),
            linear_color_stop(action_surface, 0.34),
        );

        let action_btn_group =
            SharedString::from(format!("{kind_prefix}-{action_slug}-btn-{raw_id}"));
        let ws_can_drop = workspace_id.clone();
        let tab_can_drop = tab_ref.clone();
        let ws_drag_over = workspace_id.clone();
        let tab_drag_over = tab_ref.clone();
        let ws_on_drop = workspace_id;
        let tab_on_drop = tab_ref;
        let tab_pinned = drag_payload.pinned;

        let row_dbg = format!("{kind_prefix}-row:{raw_id}");
        let status_dbg = format!("{kind_prefix}-row-status:{raw_id}");
        let actions_dbg = format!("{kind_prefix}-row-actions:{raw_id}");
        let action_btn_dbg = format!("{kind_prefix}-row-{action_slug}:{raw_id}");

        let mut row = div()
            .id(row_group.clone())
            .debug_selector(move || row_dbg.clone())
            .group(row_group.clone())
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .w_full()
            .h(px(32.0))
            .pl(px(9.0))
            .pr(px(8.0))
            .rounded(px(8.0))
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .cursor_pointer();

        if !is_selected {
            row = row.hover(move |style| style.bg(hover_surface));
        }

        let mut row = row
            .on_mouse_down(MouseButton::Left, cx.listener(on_left_down))
            .on_mouse_down(MouseButton::Right, cx.listener(on_right_down))
            .on_drag(drag_payload, |dragged, offset, _window, cx| {
                cx.new(|_| DraggedSidebarPillPreview {
                    title: dragged.title.clone(),
                    icon: dragged.icon.clone(),
                    max_width: Some(px(220.0)),
                    cursor_offset: offset,
                })
            })
            .can_drop(move |value, _window, _cx| {
                value
                    .downcast_ref::<DraggedWorkspaceTab>()
                    .is_some_and(|item| {
                        item.workspace_id == ws_can_drop
                            && item.tab != tab_can_drop
                            && item.pinned == tab_pinned
                    })
            })
            .drag_over::<DraggedWorkspaceTab>(move |style, dragged, _window, _cx| {
                if dragged.workspace_id != ws_drag_over
                    || dragged.tab == tab_drag_over
                    || dragged.pinned != tab_pinned
                {
                    return style;
                }

                let highlighted = style.bg(drop_bg);

                if dragged.index < tab_index {
                    highlighted.border_b_2().border_color(drop_border)
                } else {
                    highlighted.border_t_2().border_color(drop_border)
                }
            })
            .on_drop(
                cx.listener(move |this, dragged: &DraggedWorkspaceTab, _window, cx| {
                    if dragged.workspace_id == ws_on_drop
                        && dragged.tab != tab_on_drop
                        && dragged.pinned == tab_pinned
                    {
                        this.store.update(cx, |store, cx| {
                            store.reorder_workspace_tab(
                                &dragged.workspace_id,
                                &dragged.tab,
                                &tab_on_drop,
                                cx,
                            );
                        });
                    }
                }),
            )
            .child(title_cluster);

        if let Some(trailing_status) = trailing_status {
            row = row.child(
                div()
                    .debug_selector(move || status_dbg.clone())
                    .flex()
                    .items_center()
                    .justify_end()
                    .pl(px(2.0))
                    .flex_shrink_0()
                    .opacity(1.0)
                    .group_hover(row_group.clone(), |style| style.opacity(0.0))
                    .child(trailing_status),
            );
        }

        row.child(
            div()
                .debug_selector(move || actions_dbg.clone())
                .absolute()
                .right(px(4.0))
                .top_0()
                .bottom_0()
                .flex()
                .items_center()
                .pl(px(18.0))
                .rounded_r(px(7.0))
                .bg(actions_fade)
                .opacity(0.0)
                .group_hover(row_group, |style| style.opacity(1.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .id(SharedString::from(format!(
                            "{kind_prefix}-row-{action_slug}-{raw_id}"
                        )))
                        .debug_selector(move || action_btn_dbg.clone())
                        .group(action_btn_group.clone())
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .hover(move |style| style.bg(action_hover_bg))
                        .tooltip(tooltip_text(action_tooltip))
                        .on_mouse_down(MouseButton::Left, cx.listener(on_action))
                        .child(
                            svg()
                                .path(action_icon.path())
                                .size(px(13.0))
                                .flex_shrink_0()
                                .text_color(base_action_fg)
                                .group_hover(action_btn_group, move |style| {
                                    style.text_color(hover_action_fg)
                                }),
                        ),
                ),
        )
        .into_any_element()
    }

    pub(super) fn render_chat_row(
        &self,
        chat: &ChatSummary,
        chat_index: usize,
        current_ms: u64,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let is_selected = self.last_slice.active_surface == ActiveSurface::Workspace
            && self.last_slice.active_chat_id.as_ref() == Some(&chat.chat_id);
        let is_editing =
            self.editing_target.as_ref() == Some(&SidebarInlineEdit::Chat(chat.chat_id.clone()));
        let is_menu_open = self.open_chat_menu_id() == Some(&chat.chat_id);
        let row_group = SharedString::from(format!("chat-row-{}", chat.chat_id.as_str()));

        let title_fg = if is_selected || is_menu_open {
            theme.fg_primary
        } else if chat.hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let hover_title_fg = theme.fg_primary;

        let provider_meta = self.provider_meta(&chat.provider_id);
        let provider_logo = resolve_provider_logo(
            Some(chat.provider_type),
            provider_meta.map(|meta| meta.icon.as_str()),
        );
        let provider_accent = provider_meta.and_then(|meta| meta.accent_color.clone());

        let display_title = display_chat_title(&chat.title, cx);
        let title_str = display_title.to_string();
        let relative = chat
            .last_activity_at_ms
            .map(|ts| format_relative_time(ts, current_ms));
        let tab_ref = WorkspaceTabRef::Chat(chat.chat_id.clone());

        let drag_payload = DraggedWorkspaceTab {
            tab: tab_ref.clone(),
            workspace_id: chat.workspace_id.clone(),
            title: title_str.clone(),
            icon: DraggedPillIcon::Chat {
                provider_logo,
                provider_accent,
            },
            index: chat_index,
            pinned: chat.pinned,
        };

        let mut title_cluster = div().flex().items_center().gap(px(4.0)).flex_1().min_w_0();

        if chat.pinned {
            let pin_id = chat.chat_id.clone();

            title_cluster = title_cluster.child(
                div()
                    .debug_selector(move || format!("chat-row-pin:{}", pin_id.as_str()))
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .child(
                        Icon::new(IconName::Pin)
                            .size(px(11.5))
                            .color(theme.fg_muted),
                    ),
            );
        }

        if chat.parent_chat_id.is_some() {
            let fork_id = chat.chat_id.clone();

            title_cluster = title_cluster.child(
                div()
                    .id(SharedString::from(format!(
                        "chat-row-fork-{}",
                        chat.chat_id.as_str()
                    )))
                    .debug_selector(move || format!("chat-row-fork:{}", fork_id.as_str()))
                    .flex_shrink_0()
                    .tooltip(tooltip_text(tr!(cx, "chat.fork_tooltip")))
                    .child(
                        Icon::new(IconName::GitFork)
                            .size(px(11.5))
                            .color(theme.fg_muted),
                    ),
            );
        }

        let title_dbg_id = chat.chat_id.clone();

        title_cluster = title_cluster.child(
            div()
                .debug_selector(move || format!("chat-row-title:{}", title_dbg_id.as_str()))
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(13.0))
                .line_height(px(18.0))
                .font_weight(FontWeight::NORMAL)
                .text_color(title_fg)
                .group_hover(row_group, move |style| style.text_color(hover_title_fg))
                .child(display_title),
        );

        if chat.has_external_update {
            let ext_id = chat.chat_id.clone();

            title_cluster = title_cluster.child(
                div()
                    .id(SharedString::from(format!(
                        "chat-row-ext-dot-{}",
                        chat.chat_id.as_str()
                    )))
                    .debug_selector(move || format!("chat-row-external-dot:{}", ext_id.as_str()))
                    .size(px(6.0))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(theme.danger)
                    .tooltip(tooltip_text(tr!(cx, "chat.external_update_tooltip"))),
            );
        }

        let has_content = chat.has_content();

        let (action_slug, action_icon, action_tooltip) = if has_content {
            ("archive", IconName::Archive, tr!(cx, "chat.archive"))
        } else {
            ("close", IconName::X, tr!(cx, "chat.close_tab"))
        };

        let chat_id_left = chat.chat_id.clone();
        let title_left = title_str.clone();
        let chat_id_right = chat.chat_id.clone();
        let title_right = title_str.clone();
        let hibernated = chat.hibernated;
        let chat_id_action = chat.chat_id.clone();
        let title_action = title_str;

        self.render_tab_row(
            "chat",
            chat.chat_id.as_str().to_string(),
            chat.workspace_id.clone(),
            tab_ref,
            chat_index,
            is_selected,
            is_editing,
            is_menu_open,
            drag_payload,
            title_cluster.into_any_element(),
            render_chat_trailing_status(chat, relative, cx),
            action_slug,
            action_icon,
            action_tooltip,
            move |this, event, window, cx| {
                if event.click_count >= 2 {
                    cx.stop_propagation();
                    this.start_rename(chat_id_left.clone(), &title_left, window, cx);
                    return;
                }

                window.prevent_default();
                this.store
                    .update(cx, |store, cx| store.select_chat(&chat_id_left, cx));
                cx.emit(super::SidebarEvent::ChatTabClicked);
            },
            move |this, event, _window, cx| {
                cx.stop_propagation();

                this.context_menu.open(
                    SidebarContextMenu::Chat {
                        chat_id: chat_id_right.clone(),
                        display_title: title_right.clone(),
                        hibernated,
                        anchor: SidebarMenuAnchor::Cursor(event.position + point(px(2.0), px(2.0))),
                    },
                    cx,
                );
            },
            move |this, _event, _window, cx| {
                cx.stop_propagation();

                if has_content {
                    this.request_archive_chat(chat_id_action.clone(), title_action.clone(), cx);
                } else {
                    this.request_close_chat(chat_id_action.clone(), title_action.clone(), cx);
                }
            },
            palette,
            cx,
        )
    }

    pub(super) fn render_terminal_row(
        &self,
        term: &TerminalSummary,
        tab_index: usize,
        palette: &SidebarRowPalette,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let is_selected = self.last_slice.active_surface == ActiveSurface::Workspace
            && self.last_slice.active_terminal_id.as_ref() == Some(&term.id);
        let is_editing =
            self.editing_target.as_ref() == Some(&SidebarInlineEdit::Terminal(term.id.clone()));
        let is_menu_open = self.open_terminal_menu_id() == Some(&term.id);
        let row_group = SharedString::from(format!("terminal-row-{}", term.id.as_str()));

        let title_fg = if is_selected || is_menu_open {
            theme.fg_primary
        } else if term.hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let hover_title_fg = theme.fg_primary;

        let profile_icon_key = find_terminal_profile(
            &self.last_slice.terminal_profiles,
            term.profile_id.as_deref(),
        )
        .map(|profile| profile.icon);
        let icon_name = terminal_profile_icon(profile_icon_key);

        let fallback_title = tr!(cx, "terminal.default_title");
        let display_title =
            terminal_display_title(term, &self.last_slice.terminal_profiles, &fallback_title);
        let title_for_rename = term
            .custom_title
            .clone()
            .unwrap_or_else(|| display_title.clone());
        let tab_ref = WorkspaceTabRef::Terminal(term.id.clone());

        let drag_payload = DraggedWorkspaceTab {
            tab: tab_ref.clone(),
            workspace_id: term.workspace_id.clone(),
            title: display_title.clone(),
            icon: DraggedPillIcon::Terminal(icon_name),
            index: tab_index,
            pinned: false,
        };

        let title_dbg_id = term.id.clone();

        let title_cluster = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .flex_1()
            .min_w_0()
            .child(
                Icon::new(icon_name)
                    .size(px(13.0))
                    .color(if term.hibernated {
                        theme.fg_muted.opacity(0.70)
                    } else {
                        theme.fg_muted
                    }),
            )
            .child(
                div()
                    .debug_selector(move || format!("terminal-row-title:{}", title_dbg_id.as_str()))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::NORMAL)
                    .text_color(title_fg)
                    .group_hover(row_group, move |style| style.text_color(hover_title_fg))
                    .child(display_title.clone()),
            );

        let term_id_left = term.id.clone();
        let term_id_right = term.id.clone();
        let title_right = display_title.clone();
        let hibernated = term.hibernated;
        let term_id_action = term.id.clone();
        let title_action = display_title;

        self.render_tab_row(
            "terminal",
            term.id.as_str().to_string(),
            term.workspace_id.clone(),
            tab_ref,
            tab_index,
            is_selected,
            is_editing,
            is_menu_open,
            drag_payload,
            title_cluster.into_any_element(),
            render_terminal_trailing_status(term, cx),
            "close",
            IconName::X,
            tr!(cx, "terminal.close_tab"),
            move |this, event, window, cx| {
                if event.click_count >= 2 {
                    cx.stop_propagation();
                    this.start_terminal_rename(term_id_left.clone(), &title_for_rename, window, cx);
                    return;
                }

                window.prevent_default();
                this.store
                    .update(cx, |store, cx| store.select_terminal(&term_id_left, cx));
            },
            move |this, event, _window, cx| {
                cx.stop_propagation();

                this.context_menu.open(
                    SidebarContextMenu::Terminal {
                        terminal_id: term_id_right.clone(),
                        display_title: title_right.clone(),
                        hibernated,
                        anchor: SidebarMenuAnchor::Cursor(event.position + point(px(2.0), px(2.0))),
                    },
                    cx,
                );
            },
            move |this, _event, _window, cx| {
                cx.stop_propagation();
                this.request_close_terminal(term_id_action.clone(), title_action.clone(), cx);
            },
            palette,
            cx,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatTrailingStatus {
    Hibernated,
    Agent(AgentVisualStatus),
    AuthRequired,
    RelativeTime,
}

fn resolve_chat_trailing_status(chat: &ChatSummary) -> ChatTrailingStatus {
    if chat.hibernated {
        return ChatTrailingStatus::Hibernated;
    }

    let main_loading = is_chat_busy(chat) || chat.activity.active_subagent_count > 0;
    let bg_working_only = !main_loading && chat.activity.active_background_task_count > 0;
    let pending_icon = (chat.phase == ChatPhase::AwaitingPermission
        || chat.activity.pending_blocker_title.is_some())
    .then_some(IconName::Bell);

    let resolved = resolve_agent_visual_status(
        pending_icon,
        bg_working_only,
        main_loading,
        chat.activity.has_unread,
        AgentVisualStatus::Idle { icon: None },
    );

    if !matches!(resolved, AgentVisualStatus::Idle { .. }) {
        return ChatTrailingStatus::Agent(resolved);
    }

    match chat.phase {
        ChatPhase::AuthRequired => ChatTrailingStatus::AuthRequired,
        _ => ChatTrailingStatus::RelativeTime,
    }
}

fn render_chat_trailing_status(
    chat: &ChatSummary,
    relative_time: Option<String>,
    cx: &Context<SidebarView>,
) -> Option<AnyElement> {
    let theme = cx.theme();

    match resolve_chat_trailing_status(chat) {
        ChatTrailingStatus::Hibernated => Some(
            Icon::new(IconName::Moon)
                .size(px(13.0))
                .color(theme.fg_muted.opacity(0.70))
                .into_any_element(),
        ),
        ChatTrailingStatus::Agent(resolved) => {
            let icon_color = match resolved {
                AgentVisualStatus::PendingInteraction { .. } => Some(theme.warn),
                AgentVisualStatus::BackgroundWorking => Some(theme.accent),
                AgentVisualStatus::Loading => Some(theme.fg_secondary),
                AgentVisualStatus::Unread => Some(theme.accent),
                _ => None,
            };

            let mut icon = AgentStatusIcon::new(
                SharedString::from(format!("sidebar-chat-status-{}", chat.chat_id.as_str())),
                resolved,
            )
            .size(px(14.0));

            if let Some(color) = icon_color {
                icon = icon.color(color);
            }

            Some(icon.into_any_element())
        }
        ChatTrailingStatus::AuthRequired => Some(
            Icon::new(IconName::Lock)
                .size(px(14.0))
                .color(theme.warn)
                .into_any_element(),
        ),
        ChatTrailingStatus::RelativeTime => relative_time.map(|relative_time| {
            div()
                .debug_selector({
                    let chat_id = chat.chat_id.clone();
                    move || format!("chat-row-time:{}", chat_id.as_str())
                })
                .text_size(px(11.5))
                .text_color(theme.fg_muted.opacity(0.75))
                .child(relative_time)
                .into_any_element()
        }),
    }
}

fn render_terminal_trailing_status(
    term: &TerminalSummary,
    cx: &Context<SidebarView>,
) -> Option<AnyElement> {
    let theme = cx.theme();

    // Status priority: Exited > Spawning/Busy > Hibernated; idle terminals omit timestamps.
    if let TerminalRuntimeState::Exited(code) = term.state {
        let label = match code {
            Some(c) => format!("{c}"),
            None => "×".to_string(),
        };

        return Some(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(div().size(px(6.0)).rounded_full().bg(theme.warn))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.warn)
                        .child(label),
                )
                .into_any_element(),
        );
    }
    if term.state == TerminalRuntimeState::Spawning || term.busy {
        return Some(
            PromptCaretIndicator::new(SharedString::from(format!(
                "sidebar-term-caret-{}",
                term.id.as_str()
            )))
            .size(px(14.0))
            .color(theme.accent)
            .into_any_element(),
        );
    }
    if term.hibernated {
        return Some(
            Icon::new(IconName::Moon)
                .size(px(13.0))
                .color(theme.fg_muted.opacity(0.70))
                .into_any_element(),
        );
    }

    None
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
    use nmd_protocol::provider::ProviderType;

    use super::*;
    use crate::app_state::ChatActivitySummary;

    fn sample_chat() -> ChatSummary {
        ChatSummary {
            chat_id: ChatId::from("chat-1"),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("antigravity"),
            provider_type: ProviderType::Antigravity,
            cwd: "/tmp/ws".to_string(),
            auto_title: "Chat".to_string(),
            title: "Chat".to_string(),
            has_custom_title: false,
            phase: ChatPhase::Ready,
            hibernated: false,
            pinned: false,
            has_external_update: false,
            activity: ChatActivitySummary::default(),
            last_mode_id: None,
            last_model_id: None,
            last_thought_level: None,
            parent_chat_id: None,
            forked_from_turn: None,
            forked_from_item_id: None,
            created_at_ms: 1,
            updated_at_ms: 1,
            last_activity_at_ms: Some(1),
            bot_id: None,
            persisted: true,
        }
    }

    #[test]
    fn plan_artifact_and_error_use_unread_dot_without_special_icons() {
        let mut plan_chat = sample_chat();
        plan_chat.activity.plan_artifact_awaiting_review = true;
        plan_chat.activity.has_unread = true;
        assert_eq!(
            resolve_chat_trailing_status(&plan_chat),
            ChatTrailingStatus::Agent(AgentVisualStatus::Unread)
        );
        plan_chat.activity.has_unread = false;
        assert_eq!(
            resolve_chat_trailing_status(&plan_chat),
            ChatTrailingStatus::RelativeTime
        );

        let mut error_chat = sample_chat();
        error_chat.phase = ChatPhase::Error;
        error_chat.activity.has_unread = true;
        assert_eq!(
            resolve_chat_trailing_status(&error_chat),
            ChatTrailingStatus::Agent(AgentVisualStatus::Unread)
        );
        error_chat.activity.has_unread = false;
        assert_eq!(
            resolve_chat_trailing_status(&error_chat),
            ChatTrailingStatus::RelativeTime
        );
    }

    #[test]
    fn permission_blocker_auth_and_hibernated_icons_remain_intact() {
        let mut awaiting = sample_chat();
        awaiting.phase = ChatPhase::AwaitingPermission;

        assert_eq!(
            resolve_chat_trailing_status(&awaiting),
            ChatTrailingStatus::Agent(AgentVisualStatus::PendingInteraction {
                icon: IconName::Bell
            })
        );

        let mut blocker = sample_chat();
        blocker.activity.pending_blocker_title = Some("Confirm action".to_string());

        assert_eq!(
            resolve_chat_trailing_status(&blocker),
            ChatTrailingStatus::Agent(AgentVisualStatus::PendingInteraction {
                icon: IconName::Bell
            })
        );

        let mut auth = sample_chat();
        auth.phase = ChatPhase::AuthRequired;
        assert_eq!(
            resolve_chat_trailing_status(&auth),
            ChatTrailingStatus::AuthRequired
        );

        let mut hibernated = sample_chat();
        hibernated.hibernated = true;
        hibernated.activity.has_unread = true;
        assert_eq!(
            resolve_chat_trailing_status(&hibernated),
            ChatTrailingStatus::Hibernated
        );
    }
}
