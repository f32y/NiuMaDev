//! Workspace-grouped sidebar pane with `+ New Chat`, provider quick-create menu,
//! collapsible workspace groups, inline chat renaming, context menus, and Settings footer.

use std::cell::Cell;

use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, FontWeight, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};
use nmt_protocol::chat::ChatPhase;
use nmt_protocol::id::{ChatId, ProviderId, WorkspaceId};
use nmt_protocol::workspace::WorkspaceConfig;
use nmt_ui::{
    ActiveLocale, ActiveTheme, ContextMenu, ContextMenuItem, Icon, IconButton, IconName,
    ProviderIcon, ProviderLogo, Scrollbar, StatusDot, TextInputEvent, TextInputView, Theme,
    ToastTone, UiLocale, UiSize, UiTone,
};

use super::ShellOverlayState;
use crate::app_store::{ActiveSurface, AppStore, ChatSummary, SidebarSlice, format_relative_time};
use crate::runtime_bridge::now_ms;

#[derive(Clone, Debug)]
enum SidebarContextMenu {
    Chat {
        chat_id: ChatId,
        title: String,
        hibernated: bool,
        position: Point<Pixels>,
    },
    Workspace {
        workspace_id: WorkspaceId,
        name: String,
        position: Point<Pixels>,
    },
    ProviderPicker {
        workspace_id: Option<WorkspaceId>,
        position: Point<Pixels>,
    },
}

pub(crate) struct SidebarPane {
    store: Entity<AppStore>,
    overlays: Entity<ShellOverlayState>,
    last_slice: SidebarSlice,
    scroll_handle: ScrollHandle,
    editing_chat_id: Option<ChatId>,
    rename_input: Entity<TextInputView>,
    context_menu: Option<SidebarContextMenu>,
    render_count: Cell<usize>,
    _subscriptions: Vec<Subscription>,
}

impl SidebarPane {
    pub fn new(
        store: Entity<AppStore>,
        overlays: Entity<ShellOverlayState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let last_slice = store.read(cx).sidebar_slice();
        let rename_input = cx.new(|cx| TextInputView::new(cx).placeholder("Conversation title"));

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

        let rename_sub = cx.subscribe(&rename_input, |this, input, event, cx| {
            if matches!(event, TextInputEvent::Submit(_)) {
                let value = input.read(cx).text().to_string();

                this.commit_inline_rename(value, cx);
            }
        });

        Self {
            store,
            overlays,
            last_slice,
            scroll_handle: ScrollHandle::new(),
            editing_chat_id: None,
            rename_input,
            context_menu: None,
            render_count: Cell::new(0),
            _subscriptions: vec![store_sub, theme_sub, locale_sub, rename_sub],
        }
    }

    #[cfg(test)]
    pub(crate) fn render_count(&self) -> usize {
        self.render_count.get()
    }

    fn start_rename(
        &mut self,
        chat_id: ChatId,
        current_title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = None;
        self.editing_chat_id = Some(chat_id);

        let title = current_title.to_string();

        self.rename_input.update(cx, |input, cx| {
            input.set_text(title, window, cx);

            let handle = input.focus_handle(cx);

            window.focus(&handle, cx);
        });

        cx.notify();
    }

    fn commit_inline_rename(&mut self, value: String, cx: &mut Context<Self>) {
        let Some(chat_id) = self.editing_chat_id.take() else {
            return;
        };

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

    fn cancel_rename(&mut self, cx: &mut Context<Self>) {
        if self.editing_chat_id.take().is_some() {
            cx.notify();
        }
    }

    fn create_chat_or_prompt_workspace(
        &self,
        workspace_id: Option<WorkspaceId>,
        provider_id: Option<ProviderId>,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).workspaces().is_empty() {
            self.overlays.update(cx, |overlays, cx| {
                overlays.open_add_workspace(cx);
            });

            return;
        }

        let result = self.store.update(cx, |store, cx| {
            store.create_chat(workspace_id, provider_id, None, cx)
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

    fn render_workspace_group(
        &self,
        workspace: &WorkspaceConfig,
        chats: &[&ChatSummary],
        collapsed: bool,
        current_ms: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let strings = cx.strings();
        let ws_id_toggle = workspace.id.clone();
        let ws_id_new = workspace.id.clone();
        let ws_id_menu = workspace.id.clone();
        let ws_name_menu = workspace.name.clone();
        let store_toggle = self.store.clone();
        let hover_bg = theme.bg_control_hover;

        let chevron = if collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };

        let mut group = div().flex().flex_col().gap(px(2.0)).child(
            div()
                .id(SharedString::from(format!(
                    "ws-header-{}",
                    workspace.id.as_str()
                )))
                .group("ws-row")
                .flex()
                .items_center()
                .justify_between()
                .gap(px(4.0))
                .px(px(6.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(move |_event, _window, cx| {
                    store_toggle.update(cx, |store, cx| {
                        store.toggle_workspace_collapsed(&ws_id_toggle, cx);
                    });
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();

                        this.context_menu = Some(SidebarContextMenu::Workspace {
                            workspace_id: ws_id_menu.clone(),
                            name: ws_name_menu.clone(),
                            position: event.position,
                        });

                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .min_w_0()
                        .child(Icon::new(chevron).size(px(12.0)).color(theme.fg_muted))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.fg_muted)
                                .child(workspace.name.clone()),
                        ),
                )
                .child(
                    IconButton::new(
                        SharedString::from(format!("ws-add-chat-{}", workspace.id.as_str())),
                        IconName::Plus,
                    )
                    .size(UiSize::Xs)
                    .ghost()
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.create_chat_or_prompt_workspace(Some(ws_id_new.clone()), None, cx);
                    })),
                ),
        );

        if collapsed {
            return group;
        }

        if chats.is_empty() {
            return group.child(
                div()
                    .px(px(22.0))
                    .py(px(4.0))
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(strings.no_chats_yet),
            );
        }

        for chat in chats {
            group = group.child(self.render_chat_row(chat, current_ms, cx));
        }

        group
    }

    fn render_chat_row(
        &self,
        chat: &ChatSummary,
        current_ms: u64,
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
                .px(px(4.0))
                .py(px(2.0))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();

                        this.cancel_rename(cx);
                    }
                }))
                .child(self.rename_input.clone());
        }

        let bg = if is_selected {
            theme.bg_control
        } else {
            theme.bg_frame
        };

        let fg = if is_selected {
            theme.fg_primary
        } else if chat.hibernated {
            theme.fg_muted
        } else {
            theme.fg_secondary
        };

        let hover_bg = theme.bg_control_hover;
        let chat_id_select = chat.chat_id.clone();
        let chat_id_rename = chat.chat_id.clone();
        let title_for_rename = chat.title.clone();
        let chat_id_menu = chat.chat_id.clone();
        let title_for_menu = chat.title.clone();
        let hibernated_for_menu = chat.hibernated;
        let store_select = self.store.clone();
        let relative = format_relative_time(chat.updated_at_ms, current_ms);

        let leading = render_chat_indicator(chat, fg, cx);

        div()
            .id(SharedString::from(format!(
                "chat-row-{}",
                chat.chat_id.as_str()
            )))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .w_full()
            .h(px(32.0))
            .px(px(8.0))
            .rounded(px(8.0))
            .bg(bg)
            .cursor_pointer()
            .hover(move |style| style.bg(hover_bg))
            .on_mouse_down(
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

                    this.context_menu = Some(SidebarContextMenu::Chat {
                        chat_id: chat_id_menu.clone(),
                        title: title_for_menu.clone(),
                        hibernated: hibernated_for_menu,
                        position: event.position,
                    });

                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .flex_1()
                    .min_w_0()
                    .child(leading)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(13.0))
                            .font_weight(if is_selected {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(fg)
                            .child(chat.title.clone()),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(11.0))
                    .text_color(theme.fg_muted)
                    .child(relative),
            )
    }

    fn render_context_menu(&self, cx: &Context<Self>) -> Option<ContextMenu> {
        let menu = self.context_menu.as_ref()?;
        let strings = cx.strings();
        let this_dismiss = cx.entity().clone();

        match menu {
            SidebarContextMenu::Chat {
                chat_id,
                title,
                hibernated,
                position,
            } => {
                let this_rename = cx.entity().clone();
                let this_fork = cx.entity().clone();
                let this_hib = cx.entity().clone();
                let this_del = cx.entity().clone();

                let chat_id_rename = chat_id.clone();
                let title_rename = title.clone();
                let chat_id_fork = chat_id.clone();
                let chat_id_hib = chat_id.clone();
                let chat_id_del = chat_id.clone();
                let title_del = title.clone();
                let is_hibernated = *hibernated;

                let hib_label = if is_hibernated {
                    strings.resume_chat
                } else {
                    strings.hibernate
                };

                let hib_icon = if is_hibernated {
                    IconName::Play
                } else {
                    IconName::Moon
                };

                let items = vec![
                    ContextMenuItem::action(strings.rename, move |window, cx| {
                        this_rename.update(cx, |this, cx| {
                            this.start_rename(chat_id_rename.clone(), &title_rename, window, cx);
                        });
                    })
                    .with_icon(IconName::Pencil),
                    ContextMenuItem::action(strings.fork_chat, move |_window, cx| {
                        this_fork.update(cx, |this, cx| {
                            this.context_menu = None;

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

                            cx.notify();
                        });
                    })
                    .with_icon(IconName::GitFork),
                    ContextMenuItem::action(hib_label, move |_window, cx| {
                        this_hib.update(cx, |this, cx| {
                            this.context_menu = None;

                            this.store.update(cx, |store, cx| {
                                if is_hibernated {
                                    store.resume_chat(&chat_id_hib, cx);
                                } else {
                                    store.hibernate_chat(&chat_id_hib, cx);
                                }
                            });

                            cx.notify();
                        });
                    })
                    .with_icon(hib_icon),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(strings.delete, move |_window, cx| {
                        this_del.update(cx, |this, cx| {
                            this.context_menu = None;

                            this.overlays.update(cx, |overlays, cx| {
                                overlays.confirm_delete_chat(
                                    chat_id_del.clone(),
                                    title_del.clone(),
                                    cx,
                                );
                            });

                            cx.notify();
                        });
                    })
                    .with_icon(IconName::Trash)
                    .danger(),
                ];

                Some(
                    ContextMenu::new("sidebar-chat-context-menu", *position, items).on_dismiss(
                        move |_window, cx| {
                            this_dismiss.update(cx, |this, cx| {
                                this.context_menu = None;

                                cx.notify();
                            });
                        },
                    ),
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
                    ContextMenuItem::action(strings.new_chat, move |_window, cx| {
                        this_new.update(cx, |this, cx| {
                            this.context_menu = None;
                            this.create_chat_or_prompt_workspace(Some(ws_id_new.clone()), None, cx);
                            cx.notify();
                        });
                    })
                    .with_icon(IconName::Plus),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(strings.delete, move |_window, cx| {
                        this_del.update(cx, |this, cx| {
                            this.context_menu = None;

                            this.overlays.update(cx, |overlays, cx| {
                                overlays.confirm_delete_workspace(
                                    ws_id_del.clone(),
                                    ws_name_del.clone(),
                                    cx,
                                );
                            });

                            cx.notify();
                        });
                    })
                    .with_icon(IconName::Trash)
                    .danger(),
                ];

                Some(
                    ContextMenu::new("sidebar-ws-context-menu", *position, items).on_dismiss(
                        move |_window, cx| {
                            this_dismiss.update(cx, |this, cx| {
                                this.context_menu = None;

                                cx.notify();
                            });
                        },
                    ),
                )
            }
            SidebarContextMenu::ProviderPicker {
                workspace_id,
                position,
            } => {
                let mut items = vec![ContextMenuItem::section(strings.provider_label)];

                for provider in &self.last_slice.providers {
                    if !provider.enabled {
                        continue;
                    }

                    let this_create = cx.entity().clone();
                    let ws = workspace_id.clone();
                    let provider_id = provider.id.clone();

                    items.push(
                        ContextMenuItem::action(provider.name.clone(), move |_window, cx| {
                            this_create.update(cx, |this, cx| {
                                this.context_menu = None;

                                this.create_chat_or_prompt_workspace(
                                    ws.clone(),
                                    Some(provider_id.clone()),
                                    cx,
                                );

                                cx.notify();
                            });
                        })
                        .with_icon(IconName::Bot),
                    );
                }

                Some(
                    ContextMenu::new("sidebar-provider-picker", *position, items).on_dismiss(
                        move |_window, cx| {
                            this_dismiss.update(cx, |this, cx| {
                                this.context_menu = None;

                                cx.notify();
                            });
                        },
                    ),
                )
            }
        }
    }
}

impl Render for SidebarPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count.set(self.render_count.get() + 1);

        let theme = cx.theme();
        let strings = cx.strings();
        let hover_bg = theme.bg_control_hover;
        let current_ms = now_ms();

        let is_settings = self.last_slice.active_surface == ActiveSurface::Settings;

        let settings_bg = if is_settings {
            theme.bg_control
        } else {
            theme.bg_frame
        };

        let settings_fg = if is_settings {
            theme.fg_primary
        } else {
            theme.fg_muted
        };

        let store_settings = self.store.clone();
        let overlays_add_ws = self.overlays.clone();

        let mut list_content = div().flex().flex_col().gap(px(10.0)).pb(px(12.0));

        if self.last_slice.workspaces.is_empty() {
            list_content = list_content.child(
                div()
                    .px(px(10.0))
                    .py(px(12.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(px(12.0))
                    .line_height(px(17.0))
                    .text_color(theme.fg_muted)
                    .child(strings.no_workspaces_yet),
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

                list_content = list_content.child(
                    self.render_workspace_group(workspace, &ws_chats, collapsed, current_ms, cx),
                );
            }
        }

        list_content = list_content.child(
            div()
                .id("sidebar-add-workspace")
                .flex()
                .items_center()
                .gap(px(7.0))
                .w_full()
                .h(px(30.0))
                .px(px(8.0))
                .rounded(px(8.0))
                .text_size(px(12.0))
                .text_color(theme.fg_muted)
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(move |_event, _window, cx| {
                    overlays_add_ws.update(cx, |overlays, cx| {
                        overlays.open_add_workspace(cx);
                    });
                })
                .child(
                    Icon::new(IconName::Folder)
                        .size(px(14.0))
                        .color(theme.fg_muted),
                )
                .child(strings.add_workspace),
        );

        let mut root = div()
            .flex()
            .flex_col()
            .size_full()
            .px(px(10.0))
            .pb(px(10.0))
            .bg(theme.bg_frame)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .pb(px(10.0))
                    .child(
                        div()
                            .id("sidebar-new-chat")
                            .flex()
                            .flex_1()
                            .items_center()
                            .gap(px(8.0))
                            .h(px(32.0))
                            .px(px(10.0))
                            .rounded(px(8.0))
                            .bg(theme.bg_control)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.fg_primary)
                            .cursor_pointer()
                            .hover(move |style| style.bg(hover_bg))
                            .on_click(cx.listener(|this, _event, _window, cx| {
                                this.create_chat_or_prompt_workspace(None, None, cx);
                            }))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                                    cx.stop_propagation();

                                    this.context_menu = Some(SidebarContextMenu::ProviderPicker {
                                        workspace_id: this.last_slice.active_workspace_id.clone(),
                                        position: event.position,
                                    });

                                    cx.notify();
                                }),
                            )
                            .child(
                                Icon::new(IconName::Plus)
                                    .size(px(15.0))
                                    .color(theme.fg_primary),
                            )
                            .child(strings.new_chat),
                    )
                    .child(
                        div()
                            .id("sidebar-new-chat-provider-trigger")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                                    cx.stop_propagation();

                                    this.context_menu = Some(SidebarContextMenu::ProviderPicker {
                                        workspace_id: this.last_slice.active_workspace_id.clone(),
                                        position: event.position,
                                    });

                                    cx.notify();
                                }),
                            )
                            .child(
                                IconButton::new(
                                    "sidebar-new-chat-provider-btn",
                                    IconName::ChevronDown,
                                )
                                .size(UiSize::Sm)
                                .soft(),
                            ),
                    ),
            )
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
            .child(
                div().pt(px(6.0)).child(
                    div()
                        .id("nav-settings")
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .w_full()
                        .h(px(32.0))
                        .px(px(10.0))
                        .rounded(px(8.0))
                        .bg(settings_bg)
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover_bg))
                        .on_click(move |_event, _window, cx| {
                            store_settings.update(cx, |store, cx| {
                                store.set_surface(ActiveSurface::Settings, cx);
                            });
                        })
                        .child(
                            Icon::new(IconName::Settings)
                                .size(px(15.0))
                                .color(settings_fg),
                        )
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(if is_settings {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(settings_fg)
                                .child(strings.settings),
                        ),
                ),
            );

        if let Some(menu) = self.render_context_menu(cx) {
            root = root.child(menu);
        }

        root
    }
}

fn render_chat_indicator(chat: &ChatSummary, fg: Hsla, cx: &Context<SidebarPane>) -> AnyElement {
    if chat.hibernated {
        return StatusDot::new(UiTone::Neutral).into_any_element();
    }

    match chat.phase {
        ChatPhase::Starting
        | ChatPhase::Replaying
        | ChatPhase::Prompting
        | ChatPhase::Cancelling => StatusDot::new(UiTone::Accent).into_any_element(),
        ChatPhase::AwaitingPermission | ChatPhase::AuthRequired => {
            StatusDot::new(UiTone::Warn).into_any_element()
        }
        ChatPhase::Error => StatusDot::new(UiTone::Danger).into_any_element(),
        ChatPhase::Idle | ChatPhase::Ready | ChatPhase::Closed => {
            let logo = ProviderLogo::resolve(Some(chat.provider_kind), None);

            if let Some(logo) = logo {
                ProviderIcon::new(Some(logo))
                    .size(px(14.0))
                    .into_any_element()
            } else {
                let _ = cx;

                Icon::new(IconName::Bot)
                    .size(px(14.0))
                    .color(fg)
                    .into_any_element()
            }
        }
    }
}
