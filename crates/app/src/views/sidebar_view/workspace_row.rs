//! Workspace group headers, inline rename rows, drag-and-drop workspace reordering, and
//! collapsible workspace bodies for [`SidebarView`].

use gpui::{
    AnyElement, AppContext, Context, FontWeight, Hsla, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, point, px, svg,
};
use nmd_app_core::ToastMessage;
use nmd_i18n::tr;
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{
    ActiveTheme, Badge, CollapsibleReveal, IconName, MenuTrigger, StyledExt, UiTone, tooltip_text,
    v_flex, v_stack,
};

use crate::app_state::ResolvedTabSlot;
use crate::views::app_actions::emit_err_toast;
use crate::views::sidebar_view::row_chrome::{
    sidebar_action_icon_button, sidebar_hover_actions_strip,
};
use crate::views::sidebar_view::{
    DraggedPillIcon, DraggedSidebarPillPreview, DraggedWorkspace, SidebarContextMenu,
    SidebarInlineEdit, SidebarMenuAnchor, SidebarView, WORKSPACE_TAB_BODY_INDENT,
    workspace_disclosure_key,
};

impl SidebarView {
    pub(super) fn render_inline_rename_row(
        &self,
        id: SharedString,
        dbg: String,
        pl_px: f32,
        leading_icon: Option<(IconName, Hsla)>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();

        let mut row = div()
            .id(id)
            .debug_selector(move || dbg.clone())
            .flex()
            .items_center()
            .w_full()
            .h(px(32.0))
            .pl(px(pl_px))
            .pr(px(8.0))
            .surface(8.0, theme.sidebar_selected_border, theme.sidebar_selected)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down_out(cx.listener(|this, _event, window, cx| {
                this.cancel_rename(window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.cancel_rename(window, cx);
                }
            }));

        if let Some((icon, color)) = leading_icon {
            row = row
                .child(
                    svg()
                        .path(icon.path())
                        .size(px(16.0))
                        .flex_shrink_0()
                        .text_color(color),
                )
                .child(
                    div()
                        .flex_min_w_0()
                        .child(self.inline_rename.input().clone()),
                );
        } else {
            row = row.child(self.inline_rename.input().clone());
        }

        row.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_workspace_group(
        &self,
        workspace: &WorkspaceConfig,
        ws_index: usize,
        tabs: &[ResolvedTabSlot],
        collapsed: bool,
        current_ms: u64,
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

        let is_editing_ws = self
            .inline_rename
            .is_editing_target(&SidebarInlineEdit::Workspace(workspace.id.clone()));
        let hover_surface = theme.sidebar_hover;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;
        let base_fg = theme.fg_muted;
        let hover_fg = theme.fg_secondary;

        let is_temporary = workspace.temporary;

        let folder_icon = match (is_temporary, collapsed) {
            (true, true) => IconName::FolderClock,
            (true, false) => IconName::FolderOpenClock,
            (false, true) => IconName::Folder,
            (false, false) => IconName::FolderOpen,
        };

        let ws_header = if is_editing_ws {
            self.render_inline_rename_row(
                SharedString::from(format!("ws-header-edit-{}", workspace.id.as_str())),
                format!("ws-header-edit:{}", workspace.id.as_str()),
                7.0,
                Some((folder_icon, hover_fg)),
                cx,
            )
        } else {
            // Keep row highlight active while a workspace menu is open so the fade mask
            // underneath the action strip blends seamlessly into the row background.
            let header_bg = if is_ws_menu_open {
                hover_surface
            } else {
                Hsla::transparent_black()
            };

            let this_ws_more = cx.entity().clone();
            let this_ws_new_tab = cx.entity().clone();

            let ws_more_btn = MenuTrigger::new(sidebar_action_icon_button(
                SharedString::from(format!("ws-more-{}", workspace.id.as_str())),
                format!("ws-more:{}", workspace.id.as_str()),
                SharedString::from(format!("ws-more-btn-{}", workspace.id.as_str())),
                IconName::EllipsisVertical,
                px(13.0),
                theme,
            ))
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
                sidebar_action_icon_button(
                    SharedString::from(format!("ws-add-chat-{}", workspace.id.as_str())),
                    format!("ws-add-chat:{}", workspace.id.as_str()),
                    SharedString::from(format!("ws-add-btn-{}", workspace.id.as_str())),
                    IconName::Plus,
                    px(14.0),
                    theme,
                )
                .tooltip(tooltip_text(tr!(cx, "nav.new_chat"))),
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

            let temp_tooltip = tr!(cx, "workspace.temporary_tooltip");

            let mut ws_label_row = div()
                .debug_selector({
                    let ws_id = workspace.id.clone();
                    move || format!("ws-toggle:{}", ws_id.as_str())
                })
                .flex()
                .items_center()
                .gap(px(6.0))
                .flex_min_w_0()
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
                        .truncate()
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
                        .child(
                            Badge::new(tr!(cx, "workspace.temporary_badge"))
                                .tone(UiTone::Neutral)
                                .compact(),
                        ),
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
                                emit_err_toast(
                                    &this.overlays,
                                    ToastMessage::ReorderFailed,
                                    err,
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
                    sidebar_hover_actions_strip(
                        format!("ws-actions:{}", workspace.id.as_str()),
                        hover_surface,
                        16.0,
                        8.0,
                        is_ws_menu_open,
                        ws_group,
                    )
                    .id(SharedString::from(format!(
                        "ws-actions-{}",
                        workspace.id.as_str()
                    )))
                    .gap(px(2.0))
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
        let mut group = v_flex().child(ws_header);

        if !is_mounted {
            return group;
        }

        // Put the 1px spacing inside the collapsible body so collapsing to 0px and unmounting
        // produces zero vertical jump for sibling workspaces below.
        let mut body = v_stack(1.0)
            .relative()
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
                            body =
                                body.child(self.render_chat_row(chat, tab_index, current_ms, cx));
                        }
                    }
                    ResolvedTabSlot::Terminal(term_idx) => {
                        if let Some(term) = self.last_slice.terminals.get(term_idx) {
                            body = body.child(self.render_terminal_row(term, tab_index, cx));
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
}
