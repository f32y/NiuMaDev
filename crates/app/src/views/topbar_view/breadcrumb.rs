//! Breadcrumb path rendering and inline chat/terminal title rename handlers for [`TopbarView`].

use gpui::{
    Context, FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div,
    px,
};
use nmd_i18n::tr;
use nmd_remote_core::protocol::RemoteCommand;
use nmd_terminal_ui::{render_terminal_status_badges, terminal_profile_icon};
use nmd_ui::{ActiveTheme, Icon, IconName, StyledExt, h_stack};

use crate::app_state::{ActiveSurface, TopbarSlice, display_chat_title};
use crate::views::app_actions::{apply_chat_rename, apply_terminal_rename};
use crate::views::terminal_panes::build_terminal_header_status;
use crate::views::topbar_view::{InlineRenameTarget, TopbarEvent, TopbarView};
use crate::views::view_helpers::spawn_remote_command_with_toast;

impl TopbarView {
    pub(super) fn begin_inline_rename(
        &mut self,
        target: InlineRenameTarget,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = match &target {
            InlineRenameTarget::Chat(_) | InlineRenameTarget::RemoteChat { .. } => {
                tr!(cx, "chat.title_placeholder")
            }
            InlineRenameTarget::Terminal(_) => tr!(cx, "terminal.title_placeholder"),
        };

        self.inline_rename
            .begin(target, current_title, Some(placeholder), window, cx);
        cx.notify();
    }

    pub(super) fn commit_inline_rename(
        &mut self,
        value: String,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some((target, was_focused)) = self.inline_rename.take_target(window, cx) else {
            return;
        };

        if was_focused {
            cx.emit(TopbarEvent::InlineRenameEnded);
        }

        match target {
            InlineRenameTarget::Terminal(terminal_id) => {
                apply_terminal_rename(&self.store, &self.overlays, &terminal_id, &value, cx);
            }
            InlineRenameTarget::Chat(chat_id) => {
                apply_chat_rename(&self.store, &self.overlays, &chat_id, &value, cx);
            }
            InlineRenameTarget::RemoteChat { host_id, chat_id } => {
                let trimmed = value.trim().to_string();

                if !trimmed.is_empty() {
                    spawn_remote_command_with_toast(
                        &self.store,
                        &self.overlays,
                        host_id,
                        RemoteCommand::ChatRename {
                            chat_id,
                            title: trimmed,
                        },
                        cx,
                    );
                }
            }
        }

        cx.notify();
    }

    pub(super) fn cancel_inline_rename(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(was_focused) = self.inline_rename.cancel(window, cx) {
            if was_focused {
                cx.emit(TopbarEvent::InlineRenameEnded);
            }
            cx.notify();
        }
    }

    fn render_inline_rename_input(&self, id: &'static str, cx: &Context<Self>) -> impl IntoElement {
        let input = self.inline_rename.input().clone();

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

    pub(super) fn render_breadcrumb(
        &self,
        slice: &TopbarSlice,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();

        let mut container = h_stack(8.0)
            .flex_min_w_0()
            .text_size(px(13.0))
            .line_height(px(18.0))
            .font_weight(FontWeight::NORMAL);

        if slice.active_surface != ActiveSurface::Workspace {
            let section_label = match slice.active_surface {
                ActiveSurface::Workspace => SharedString::new_static(""),
                ActiveSurface::Feed => tr!(cx, "nav.feed"),
                ActiveSurface::NewChat => tr!(cx, "nav.new_chat"),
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

        if let Some(remote) = &self.remote_breadcrumb {
            let is_bot_chat = remote.bot_id.is_some();

            container = container.child(
                h_stack(6.0)
                    .flex_shrink_0()
                    .text_color(if remote.workspace_name.is_some() || is_bot_chat {
                        theme.fg_muted
                    } else {
                        theme.fg_primary
                    })
                    .child(
                        Icon::new(if is_bot_chat {
                            IconName::Cloud
                        } else {
                            IconName::Monitor
                        })
                        .size(px(13.0))
                        .color(theme.fg_muted),
                    )
                    .child(remote.host_name.clone()),
            );

            if let Some(bot_name) = &remote.bot_name {
                container = container
                    .child(div().text_color(theme.fg_muted).child("/"))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.fg_muted)
                            .child(bot_name.clone()),
                    );
            } else if let Some(ws_name) = &remote.workspace_name {
                container = container
                    .child(div().text_color(theme.fg_muted).child("/"))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.fg_muted)
                            .child(ws_name.clone()),
                    );
            }

            if let (Some(chat_id), Some(raw_title)) = (&remote.chat_id, &remote.chat_title) {
                let chat_title = display_chat_title(raw_title, cx);
                container = container.child(div().text_color(theme.fg_muted).child("/"));

                let target = InlineRenameTarget::RemoteChat {
                    host_id: remote.host_id.clone(),
                    chat_id: chat_id.clone(),
                };

                if self.inline_rename.is_editing_target(&target) {
                    return container.child(
                        self.render_inline_rename_input("breadcrumb-remote-chat-rename", cx),
                    );
                }

                let title_for_rename = chat_title.to_string();

                return container.child(
                    self.render_breadcrumb_rename_chip(
                        "breadcrumb-remote-chat-title",
                        target,
                        title_for_rename,
                        cx,
                    )
                    .child(div().min_w_0().truncate().child(chat_title)),
                );
            }

            return container;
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

            if self
                .inline_rename
                .is_editing_target(&InlineRenameTarget::Terminal(term.id.clone()))
            {
                return container
                    .child(self.render_inline_rename_input("breadcrumb-terminal-rename", cx));
            }

            let term_id_rename = term.id.clone();

            let mut title_chip = self
                .render_breadcrumb_rename_chip(
                    "breadcrumb-terminal-title",
                    InlineRenameTarget::Terminal(term_id_rename),
                    term_title.clone(),
                    cx,
                )
                .gap(px(6.0))
                .child(Icon::new(icon_name).size(px(13.5)).color(theme.fg_muted))
                .child(div().min_w_0().truncate().child(term_title));

            let term_status = build_terminal_header_status(
                term.hibernated,
                &term.state,
                term.cols,
                term.rows,
                term.uses_conpty,
                true,
                cx,
            );

            title_chip = title_chip.children(render_terminal_status_badges(
                &term_status,
                "topbar-term-spawning",
                theme,
            ));

            return container.child(title_chip);
        }

        let Some(chat_id) = slice.chat_id.clone() else {
            return container;
        };

        let raw_chat_title = slice.chat_title.as_deref().unwrap_or("");
        let chat_title = display_chat_title(raw_chat_title, cx);
        container = container.child(div().flex_shrink_0().text_color(theme.fg_muted).child("/"));

        if self
            .inline_rename
            .is_editing_target(&InlineRenameTarget::Chat(chat_id.clone()))
        {
            return container.child(self.render_inline_rename_input("breadcrumb-chat-rename", cx));
        }

        let title_for_rename = chat_title.to_string();

        container.child(
            self.render_breadcrumb_rename_chip(
                "breadcrumb-chat-title",
                InlineRenameTarget::Chat(chat_id),
                title_for_rename,
                cx,
            )
            .child(
                div()
                    .debug_selector(|| "breadcrumb-chat-title-text".to_string())
                    .min_w_0()
                    .truncate()
                    .child(chat_title),
            ),
        )
    }

    fn render_breadcrumb_rename_chip(
        &self,
        id: &'static str,
        target: InlineRenameTarget,
        initial_title: String,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = cx.theme();
        let hover_bg = theme.bg_control;

        div()
            .id(id)
            .debug_selector(move || id.to_string())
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
                        this.begin_inline_rename(target.clone(), &initial_title, window, cx);
                    }
                }),
            )
    }
}
