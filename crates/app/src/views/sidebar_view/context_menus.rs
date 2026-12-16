//! Context menu and New-Tab dropdown builders for workspaces, chats, and terminals.

use gpui::{Anchor, ClipboardItem, Context, SharedString, Window, point, px};
use nmd_base::id::{ChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_i18n::tr;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{ContextMenu, ContextMenuItem, IconName, OverlayMotion};

use super::super::settings_helpers::OverlayToastExt;
use super::{SidebarContextMenu, SidebarMenuAnchor, SidebarView};
use crate::app_state::{ChatSummary, SidebarProviderSummary};
use crate::utils::local_path_to_native_path_buf;

impl SidebarView {
    pub(super) fn open_workspace_menu_id(&self) -> Option<&WorkspaceId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Workspace { workspace_id, .. } => Some(workspace_id),
            SidebarContextMenu::Chat { .. }
            | SidebarContextMenu::Terminal { .. }
            | SidebarContextMenu::NewTab { .. } => None,
        }
    }

    pub(super) fn open_new_tab_menu_id(&self) -> Option<&WorkspaceId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::NewTab { workspace_id, .. } => Some(workspace_id),
            SidebarContextMenu::Chat { .. }
            | SidebarContextMenu::Terminal { .. }
            | SidebarContextMenu::Workspace { .. } => None,
        }
    }

    pub(super) fn open_chat_menu_id(&self) -> Option<&ChatId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Chat { chat_id, .. } => Some(chat_id),
            SidebarContextMenu::Terminal { .. }
            | SidebarContextMenu::Workspace { .. }
            | SidebarContextMenu::NewTab { .. } => None,
        }
    }

    pub(super) fn open_terminal_menu_id(&self) -> Option<&TerminalId> {
        let (menu, is_open) = self.context_menu.current()?;

        if !is_open {
            return None;
        }

        match menu {
            SidebarContextMenu::Terminal { terminal_id, .. } => Some(terminal_id),
            SidebarContextMenu::Chat { .. }
            | SidebarContextMenu::Workspace { .. }
            | SidebarContextMenu::NewTab { .. } => None,
        }
    }

    pub(super) fn provider_meta(
        &self,
        provider_id: &ProviderId,
    ) -> Option<&SidebarProviderSummary> {
        self.last_slice
            .providers
            .iter()
            .find(|provider| &provider.id == provider_id)
    }

    pub(super) fn menu_item(
        &self,
        label: impl Into<SharedString>,
        icon: IconName,
        selector: impl Into<SharedString>,
        handler: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> ContextMenuItem {
        let entity = cx.entity().clone();

        ContextMenuItem::action(label, move |window, cx| {
            entity.update(cx, |this, cx| handler(this, window, cx));
        })
        .with_icon(icon)
        .with_debug_selector(selector)
    }

    pub(super) fn render_context_menu(&self, cx: &Context<Self>) -> Option<ContextMenu> {
        let (menu, is_open) = self.context_menu.current()?;
        let this_dismiss = cx.entity().clone();

        let (id, anchor, items) = match menu {
            SidebarContextMenu::Chat {
                chat_id,
                display_title,
                hibernated,
                anchor,
            } => {
                let is_hibernated = *hibernated;

                let chat_summary = self.last_slice.chats.iter().find(|c| &c.chat_id == chat_id);

                let is_pinned = chat_summary.is_some_and(|c| c.pinned);
                let can_archive = chat_summary.is_some_and(ChatSummary::has_content);

                let (pin_label, pin_icon) = if is_pinned {
                    (tr!(cx, "chat.unpin"), IconName::PinOff)
                } else {
                    (tr!(cx, "chat.pin"), IconName::Pin)
                };

                let (hib_label, hib_icon) = if is_hibernated {
                    (tr!(cx, "chat.resume"), IconName::Play)
                } else {
                    (tr!(cx, "chat.hibernate"), IconName::Moon)
                };

                let items = vec![
                    self.menu_item(
                        pin_label,
                        pin_icon,
                        "sidebar-chat-menu-pin",
                        {
                            let id = chat_id.clone();
                            let next_pinned = !is_pinned;

                            move |this, _window, cx| {
                                let result = this.store.update(cx, |store, cx| {
                                    store.set_chat_pinned(&id, next_pinned, cx)
                                });

                                if let Err(err) = result {
                                    this.overlays.toast_err(
                                        "Pin failed",
                                        Some(err.to_string().into()),
                                        cx,
                                    );
                                }
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        tr!(cx, "chat.rename"),
                        IconName::Pencil,
                        "sidebar-chat-menu-rename",
                        {
                            let id = chat_id.clone();
                            let title = display_title.clone();
                            move |this, window, cx| {
                                this.start_rename(id.clone(), &title, window, cx)
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        tr!(cx, "chat.fork"),
                        IconName::GitFork,
                        "sidebar-chat-menu-fork",
                        {
                            let id = chat_id.clone();
                            move |this, _window, cx| {
                                let task =
                                    this.store.update(cx, |store, cx| store.fork_chat(&id, cx));

                                cx.spawn(async move |this, cx| {
                                    if let Err(err) = task.await {
                                        let _ = this.update(cx, |this, cx| {
                                            this.overlays.toast_err(
                                                "Fork failed",
                                                Some(err.to_string().into()),
                                                cx,
                                            );
                                        });
                                    }
                                })
                                .detach();
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        hib_label,
                        hib_icon,
                        "sidebar-chat-menu-hibernate",
                        {
                            let id = chat_id.clone();
                            let title = display_title.clone();
                            move |this, _window, cx| {
                                this.request_hibernate_or_resume_chat(
                                    id.clone(),
                                    title.clone(),
                                    is_hibernated,
                                    cx,
                                );
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        tr!(cx, "chat.archive"),
                        IconName::Archive,
                        "sidebar-chat-menu-archive",
                        {
                            let id = chat_id.clone();
                            let title = display_title.clone();
                            move |this, _window, cx| {
                                this.request_archive_chat(id.clone(), title.clone(), cx);
                            }
                        },
                        cx,
                    )
                    .disabled(!can_archive),
                    self.menu_item(
                        tr!(cx, "chat.close_tab"),
                        IconName::X,
                        "sidebar-chat-menu-close",
                        {
                            let id = chat_id.clone();
                            let title = display_title.clone();
                            move |this, _window, cx| {
                                this.request_close_chat(id.clone(), title.clone(), cx);
                            }
                        },
                        cx,
                    ),
                    ContextMenuItem::Separator,
                    self.menu_item(
                        tr!(cx, "chat.delete"),
                        IconName::Trash,
                        "sidebar-chat-menu-delete",
                        {
                            let id = chat_id.clone();
                            let title = display_title.clone();
                            move |this, _window, cx| {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.confirm_delete_chat(id.clone(), title.clone(), cx);
                                });
                            }
                        },
                        cx,
                    )
                    .danger(),
                ];

                ("sidebar-chat-context-menu", *anchor, items)
            }
            SidebarContextMenu::Terminal {
                terminal_id,
                display_title,
                hibernated,
                anchor,
            } => {
                let title_rename = self
                    .last_slice
                    .terminals
                    .iter()
                    .find(|t| &t.id == terminal_id)
                    .and_then(|t| t.custom_title.clone())
                    .unwrap_or_else(|| display_title.clone());

                let is_hibernated = *hibernated;

                let (hib_label, hib_icon) = if is_hibernated {
                    (tr!(cx, "terminal.resume"), IconName::Play)
                } else {
                    (tr!(cx, "terminal.hibernate"), IconName::Moon)
                };

                let mut items = vec![self.menu_item(
                    tr!(cx, "terminal.rename"),
                    IconName::Pencil,
                    "sidebar-terminal-menu-rename",
                    {
                        let id = terminal_id.clone();
                        move |this, window, cx| {
                            this.start_terminal_rename(id.clone(), &title_rename, window, cx);
                        }
                    },
                    cx,
                )];

                if !is_hibernated {
                    items.push(self.menu_item(
                        tr!(cx, "terminal.restart"),
                        IconName::RotateCcw,
                        "sidebar-terminal-menu-restart",
                        {
                            let id = terminal_id.clone();

                            move |this, _window, cx| {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.request_terminal_restart(id.clone(), cx);
                                });
                            }
                        },
                        cx,
                    ));
                }

                items.push(self.menu_item(
                    hib_label,
                    hib_icon,
                    "sidebar-terminal-menu-hibernate",
                    {
                        let id = terminal_id.clone();
                        let title = display_title.clone();

                        move |this, _window, cx| {
                            this.request_hibernate_or_resume_terminal(
                                id.clone(),
                                title.clone(),
                                is_hibernated,
                                cx,
                            );
                        }
                    },
                    cx,
                ));

                items.push(ContextMenuItem::Separator);

                items.push(
                    self.menu_item(
                        tr!(cx, "terminal.close_tab"),
                        IconName::X,
                        "sidebar-terminal-menu-close",
                        {
                            let id = terminal_id.clone();
                            let title = display_title.clone();

                            move |this, _window, cx| {
                                this.request_close_terminal(id.clone(), title.clone(), cx);
                            }
                        },
                        cx,
                    )
                    .danger(),
                );

                ("sidebar-terminal-context-menu", *anchor, items)
            }
            SidebarContextMenu::Workspace {
                workspace_id,
                name,
                root_path,
                anchor,
            } => {
                let closable_count = self.last_slice.closable_tab_count(workspace_id);

                let non_hibernated_count = self
                    .last_slice
                    .chats
                    .iter()
                    .filter(|c| &c.workspace_id == workspace_id && !c.hibernated)
                    .count()
                    + self
                        .last_slice
                        .terminals
                        .iter()
                        .filter(|t| {
                            &t.workspace_id == workspace_id && t.is_workspace_tab() && !t.hibernated
                        })
                        .count();

                let ws_meta = self
                    .last_slice
                    .workspaces
                    .iter()
                    .find(|ws| &ws.id == workspace_id);

                let is_temporary = ws_meta.is_some_and(|ws| ws.temporary);
                let is_pinned = ws_meta.is_some_and(|ws| ws.pinned);

                let (pin_label, pin_icon) = if is_pinned {
                    (tr!(cx, "workspace.unpin"), IconName::PinOff)
                } else {
                    (tr!(cx, "workspace.pin"), IconName::Pin)
                };

                let mut items = Vec::new();

                if is_temporary {
                    items.push(self.menu_item(
                        tr!(cx, "workspace.activate"),
                        IconName::Check,
                        "sidebar-ws-menu-activate",
                        {
                            let id = workspace_id.clone();

                            move |this, _window, cx| match this
                                .store
                                .update(cx, |store, cx| store.activate_workspace(&id, cx))
                            {
                                Ok(true) => {
                                    let title = tr!(cx, "workspace.activated");

                                    this.overlays.toast_ok(title, None, cx);
                                }
                                Ok(false) => {}
                                Err(err) => {
                                    let title = tr!(cx, "workspace.activate");

                                    this.overlays.toast_err(
                                        title,
                                        Some(err.to_string().into()),
                                        cx,
                                    );
                                }
                            }
                        },
                        cx,
                    ));

                    items.push(ContextMenuItem::Separator);
                }

                let ws_root_open = root_path.clone();

                items.extend([
                    self.menu_item(
                        tr!(cx, "nav.new_chat"),
                        IconName::Plus,
                        "sidebar-ws-menu-new-chat",
                        {
                            let id = workspace_id.clone();

                            move |this, _window, cx| {
                                this.create_chat_or_prompt_workspace(Some(id.clone()), None, cx);
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        tr!(cx, "terminal.new"),
                        IconName::Terminal,
                        "sidebar-ws-menu-new-terminal",
                        {
                            let id = workspace_id.clone();

                            move |this, _window, cx| {
                                this.create_terminal_or_prompt_workspace(
                                    Some(id.clone()),
                                    None,
                                    cx,
                                );
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        tr!(cx, "workspace.history"),
                        IconName::History,
                        "sidebar-ws-menu-history",
                        {
                            let id = workspace_id.clone();

                            move |this, _window, cx| {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.open_project_history(id.clone(), cx);
                                });
                            }
                        },
                        cx,
                    ),
                    ContextMenuItem::Separator,
                    ContextMenuItem::action(
                        tr!(cx, "workspace.open_in_file_manager"),
                        move |_window, cx| {
                            cx.open_with_system(&local_path_to_native_path_buf(&ws_root_open));
                        },
                    )
                    .with_icon(IconName::FolderOpen)
                    .with_debug_selector("sidebar-ws-menu-reveal"),
                    self.menu_item(
                        tr!(cx, "workspace.copy_path"),
                        IconName::Copy,
                        "sidebar-ws-menu-copy-path",
                        {
                            let root = root_path.clone();

                            move |this, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(root.clone()));

                                let title = tr!(cx, "workspace.path_copied");

                                this.overlays.toast_ok(title, None, cx);
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        pin_label,
                        pin_icon,
                        "sidebar-ws-menu-pin",
                        {
                            let id = workspace_id.clone();
                            let next_pinned = !is_pinned;

                            move |this, _window, cx| {
                                let result = this.store.update(cx, |store, cx| {
                                    store.set_workspace_pinned(&id, next_pinned, cx)
                                });

                                if let Err(err) = result {
                                    this.overlays.toast_err(
                                        "Pin failed",
                                        Some(err.to_string().into()),
                                        cx,
                                    );
                                }
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        tr!(cx, "workspace.rename"),
                        IconName::Pencil,
                        "sidebar-ws-menu-rename",
                        {
                            let id = workspace_id.clone();
                            let ws_name = name.clone();

                            move |this, window, cx| {
                                this.start_workspace_rename(id.clone(), &ws_name, window, cx);
                            }
                        },
                        cx,
                    ),
                    self.menu_item(
                        tr!(cx, "workspace.settings"),
                        IconName::Settings,
                        "sidebar-ws-menu-settings",
                        {
                            let id = workspace_id.clone();

                            move |this, _window, cx| {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.open_workspace_settings(id.clone(), cx);
                                });
                            }
                        },
                        cx,
                    ),
                    ContextMenuItem::Separator,
                    self.menu_item(
                        tr!(cx, "workspace.hibernate_all"),
                        IconName::Moon,
                        "sidebar-ws-menu-hibernate-all",
                        {
                            let id = workspace_id.clone();
                            let ws_name = name.clone();

                            move |this, _window, cx| {
                                this.request_hibernate_workspace_chats(
                                    id.clone(),
                                    ws_name.clone(),
                                    cx,
                                );
                            }
                        },
                        cx,
                    )
                    .disabled(non_hibernated_count == 0),
                    self.menu_item(
                        tr!(cx, "workspace.close_all"),
                        IconName::X,
                        "sidebar-ws-menu-close-all",
                        {
                            let id = workspace_id.clone();
                            let ws_name = name.clone();

                            move |this, _window, cx| {
                                this.request_close_workspace_tabs(id.clone(), ws_name.clone(), cx);
                            }
                        },
                        cx,
                    )
                    .disabled(closable_count == 0),
                    ContextMenuItem::Separator,
                    self.menu_item(
                        tr!(cx, "common.delete"),
                        IconName::Trash,
                        "sidebar-ws-menu-delete",
                        {
                            let id = workspace_id.clone();
                            let ws_name = name.clone();

                            move |this, _window, cx| {
                                this.overlays.update(cx, |overlays, cx| {
                                    overlays.confirm_delete_workspace(
                                        id.clone(),
                                        ws_name.clone(),
                                        cx,
                                    );
                                });
                            }
                        },
                        cx,
                    )
                    .danger(),
                ]);

                ("sidebar-ws-context-menu", *anchor, items)
            }
            SidebarContextMenu::NewTab {
                workspace_id,
                anchor,
            } => {
                let mut items = vec![self.menu_item(
                    tr!(cx, "workspace.new_chat_tab"),
                    IconName::Plus,
                    "sidebar-new-tab-chat",
                    {
                        let id = workspace_id.clone();
                        move |this, _window, cx| {
                            this.create_chat_or_prompt_workspace(Some(id.clone()), None, cx);
                        }
                    },
                    cx,
                )];

                let default_profile = self
                    .last_slice
                    .default_terminal_profile_id
                    .as_ref()
                    .and_then(|id| {
                        self.last_slice
                            .terminal_profiles
                            .iter()
                            .find(|profile| &profile.id == id)
                    })
                    .or_else(|| {
                        self.last_slice
                            .terminal_profiles
                            .iter()
                            .find(|profile| !profile.hidden)
                    })
                    .or_else(|| self.last_slice.terminal_profiles.first());

                if let Some(profile) = default_profile {
                    let ws_id_term = workspace_id.clone();
                    let profile_id = profile.id.clone();

                    items.push(
                        self.menu_item(
                            profile.name.clone(),
                            terminal_profile_icon(Some(profile.icon)),
                            format!("sidebar-new-tab-terminal:{}", profile.id.as_str()),
                            move |this, _window, cx| {
                                this.create_terminal_or_prompt_workspace(
                                    Some(ws_id_term.clone()),
                                    Some(profile_id.clone()),
                                    cx,
                                );
                            },
                            cx,
                        )
                        .with_badge(tr!(cx, "workspace.default_badge")),
                    );
                } else {
                    let ws_id_term = workspace_id.clone();

                    items.push(self.menu_item(
                        tr!(cx, "terminal.default_title"),
                        IconName::Terminal,
                        "sidebar-new-tab-terminal-default",
                        move |this, _window, cx| {
                            this.create_terminal_or_prompt_workspace(
                                Some(ws_id_term.clone()),
                                None,
                                cx,
                            );
                        },
                        cx,
                    ));
                }

                items.push(ContextMenuItem::Separator);

                items.push(self.menu_item(
                    tr!(cx, "workspace.manage_terminal_profiles"),
                    IconName::Settings,
                    "sidebar-new-tab-manage-terminals",
                    |this, _window, cx| {
                        this.overlays
                            .update(cx, |overlays, cx| overlays.open_terminal_settings(cx));
                    },
                    cx,
                ));

                ("sidebar-new-tab-menu", *anchor, items)
            }
        };

        let context_menu = match anchor {
            SidebarMenuAnchor::Cursor(pos) => ContextMenu::new(id, pos, items),
            SidebarMenuAnchor::Button(bounds) => ContextMenu::attached(
                id,
                bounds,
                Anchor::BottomLeft,
                Anchor::TopLeft,
                point(px(0.0), px(4.0)),
                items,
            ),
        };

        Some(
            context_menu
                .open(is_open)
                .transition_key(self.context_menu.open_epoch())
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
