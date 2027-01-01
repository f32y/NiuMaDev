//! Shared sidebar tab row chrome and chat/terminal tab row renderers for [`SidebarView`].

use gpui::{
    AnyElement, AppContext, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled,
    Window, div, point, px,
};
use nmd_app_core::{LifecycleRequest, TabCloseScope};
use nmd_base::id::WorkspaceId;
use nmd_i18n::tr;
use nmd_terminal::find_terminal_profile;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{ActiveTheme, Icon, IconName, StyledExt, h_stack, tooltip_text};

use crate::app_state::{
    ActiveSurface, ChatSummary, HostTarget, TerminalSummary, WorkspaceTabRef, display_chat_title,
    format_relative_time, terminal_display_title,
};
use crate::utils::resolve_chat_provider_logo;
use crate::views::sidebar_view::row_chrome::{
    sidebar_action_icon_button, sidebar_hover_actions_strip,
};
use crate::views::sidebar_view::row_status::{
    render_chat_trailing_status, render_terminal_trailing_status,
};
use crate::views::sidebar_view::{
    DraggedPillIcon, DraggedSidebarPillPreview, DraggedWorkspaceTab, SidebarContextMenu,
    SidebarEvent, SidebarInlineEdit, SidebarMenuAnchor, SidebarView,
};

impl SidebarView {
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
        cx: &Context<Self>,
    ) -> AnyElement {
        if is_editing {
            return self.render_inline_rename_row(
                SharedString::from(format!("{kind_prefix}-row-edit-{raw_id}")),
                format!("{kind_prefix}-row-edit:{raw_id}"),
                3.0,
                None,
                cx,
            );
        }

        let theme = cx.theme();
        let row_group = SharedString::from(format!("{kind_prefix}-row-{raw_id}"));
        let hover_surface = theme.sidebar_hover;
        let selected_surface = theme.sidebar_selected;
        let drop_bg = theme.accent_soft;
        let drop_border = theme.accent;

        let (row_bg, row_border, action_surface) = if is_selected {
            (
                selected_surface,
                theme.sidebar_selected_border,
                selected_surface,
            )
        } else if is_menu_open {
            (hover_surface, Hsla::transparent_black(), hover_surface)
        } else {
            (
                Hsla::transparent_black(),
                Hsla::transparent_black(),
                hover_surface,
            )
        };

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
            .surface(8.0, row_border, row_bg)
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
            sidebar_hover_actions_strip(actions_dbg, action_surface, 18.0, 7.0, false, row_group)
                .child(
                    sidebar_action_icon_button(
                        SharedString::from(format!("{kind_prefix}-row-{action_slug}-{raw_id}")),
                        action_btn_dbg,
                        action_btn_group,
                        action_icon,
                        px(13.0),
                        theme,
                    )
                    .tooltip(tooltip_text(action_tooltip))
                    .on_mouse_down(MouseButton::Left, cx.listener(on_action)),
                ),
        )
        .into_any_element()
    }

    pub(super) fn render_chat_row(
        &self,
        chat: &ChatSummary,
        chat_index: usize,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let is_selected = self.last_slice.active_surface == ActiveSurface::Workspace
            && !self.is_remote_target_active()
            && self.last_slice.active_chat_id.as_ref() == Some(&chat.chat_id);
        let is_editing = self
            .inline_rename
            .is_editing_target(&SidebarInlineEdit::Chat(chat.chat_id.clone()));
        let is_menu_open = self.open_chat_menu_id() == Some(&chat.chat_id);
        let row_group = SharedString::from(format!("chat-row-{}", chat.chat_id.as_str()));

        let title_fg = sidebar_tab_title_color(is_selected, is_menu_open, chat.hibernated, theme);
        let hover_title_fg = theme.fg_primary;

        let provider_meta = self.provider_meta(&chat.provider_id);
        let provider_logo = resolve_chat_provider_logo(chat, self.store.read(cx).providers());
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

        let mut title_cluster = h_stack(4.0).flex_min_w_0();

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

        title_cluster = title_cluster.child(render_sidebar_tab_title(
            format!("chat-row-title:{}", chat.chat_id.as_str()),
            title_fg,
            hover_title_fg,
            row_group,
            display_title,
        ));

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

                    this.start_inline_rename(
                        SidebarInlineEdit::Chat(chat_id_left.clone()),
                        &title_left,
                        window,
                        cx,
                    );

                    return;
                }

                window.prevent_default();
                this.store
                    .update(cx, |store, cx| store.select_chat(&chat_id_left, cx));
                cx.emit(SidebarEvent::ChatTabClicked);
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
                    this.dispatch_lifecycle(
                        LifecycleRequest::ArchiveChat {
                            chat_id: chat_id_action.clone(),
                            title: title_action.clone(),
                        },
                        None,
                        cx,
                    );
                } else {
                    this.dispatch_tab_close(
                        TabCloseScope::Single {
                            tab: WorkspaceTabRef::Chat(chat_id_action.clone()),
                            title: title_action.clone(),
                        },
                        cx,
                    );
                }
            },
            cx,
        )
    }

    pub(super) fn render_terminal_row(
        &self,
        term: &TerminalSummary,
        tab_index: usize,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let is_selected = self.last_slice.active_surface == ActiveSurface::Workspace
            && !self.is_remote_target_active()
            && self.last_slice.active_terminal_id.as_ref() == Some(&term.id);
        let is_editing = self
            .inline_rename
            .is_editing_target(&SidebarInlineEdit::Terminal(term.id.clone()));
        let is_menu_open = self.open_terminal_menu_id() == Some(&term.id);
        let row_group = SharedString::from(format!("terminal-row-{}", term.id.as_str()));

        let title_fg = sidebar_tab_title_color(is_selected, is_menu_open, term.hibernated, theme);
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

        let title_cluster = h_stack(6.0)
            .flex_min_w_0()
            .child(
                Icon::new(icon_name)
                    .size(px(13.0))
                    .color(if term.hibernated {
                        theme.fg_muted.opacity(0.70)
                    } else {
                        theme.fg_muted
                    }),
            )
            .child(render_sidebar_tab_title(
                format!("terminal-row-title:{}", term.id.as_str()),
                title_fg,
                hover_title_fg,
                row_group,
                display_title.clone(),
            ));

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

                    this.start_inline_rename(
                        SidebarInlineEdit::Terminal(term_id_left.clone()),
                        &title_for_rename,
                        window,
                        cx,
                    );

                    return;
                }

                window.prevent_default();
                this.remote_peers.update(cx, |rp, cx| {
                    rp.set_active_target(HostTarget::Local, cx);
                });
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

                this.dispatch_tab_close(
                    TabCloseScope::Single {
                        tab: WorkspaceTabRef::Terminal(term_id_action.clone()),
                        title: title_action.clone(),
                    },
                    cx,
                );
            },
            cx,
        )
    }
}

fn sidebar_tab_title_color(
    is_selected: bool,
    is_menu_open: bool,
    hibernated: bool,
    theme: &nmd_ui::Theme,
) -> Hsla {
    if is_selected || is_menu_open {
        theme.fg_primary
    } else if hibernated {
        theme.fg_muted
    } else {
        theme.fg_secondary
    }
}

fn render_sidebar_tab_title(
    dbg: String,
    title_fg: Hsla,
    hover_title_fg: Hsla,
    row_group: SharedString,
    title: impl IntoElement,
) -> Div {
    div()
        .debug_selector(move || dbg.clone())
        .ellipsis()
        .text_size(px(13.0))
        .line_height(px(18.0))
        .font_weight(FontWeight::NORMAL)
        .text_color(title_fg)
        .group_hover(row_group, move |style| style.text_color(hover_title_fg))
        .child(title)
}
