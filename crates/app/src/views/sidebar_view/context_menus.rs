//! Context menu and New-Tab dropdown builders for workspaces, chats, and terminals.

use gpui::{Anchor, Context, SharedString, Window, point, px};
use nmd_app_core::{
    LifecycleRequest, TabCloseScope, ToastMessage, WorkspaceTabRef,
    count_closable_other_workspace_tabs,
};
use nmd_base::id::{ChatId, DeviceId, ProviderId, TerminalId, WorkspaceId};
use nmd_i18n::{open_in_file_manager_label, tr};
use nmd_protocol::workspace::{ChatLifecycle, ChatType};
use nmd_remote_core::protocol::RemoteCommand;
use nmd_terminal_ui::terminal_profile_icon;
use nmd_ui::{ContextMenu, ContextMenuItem, IconName, OverlayMotion};

use crate::app_state::{ChatSummary, SidebarProviderSummary};
use crate::views::app_actions::{AppActions, copy_text_with_toast, emit_err_toast, open_target};
use crate::views::sidebar_view::{
    SidebarContextMenu, SidebarInlineEdit, SidebarMenuAnchor, SidebarView,
};

impl SidebarView {
    fn open_menu(&self) -> Option<&SidebarContextMenu> {
        let (menu, is_open) = self.context_menu.current()?;
        is_open.then_some(menu)
    }

    pub(super) fn open_workspace_menu_id(&self) -> Option<&WorkspaceId> {
        match self.open_menu()? {
            SidebarContextMenu::Workspace { workspace_id, .. } => Some(workspace_id),
            _ => None,
        }
    }

    pub(super) fn open_new_tab_menu_id(&self) -> Option<&WorkspaceId> {
        match self.open_menu()? {
            SidebarContextMenu::NewTab { workspace_id, .. } => Some(workspace_id),
            _ => None,
        }
    }

    pub(super) fn open_chat_menu_id(&self) -> Option<&ChatId> {
        match self.open_menu()? {
            SidebarContextMenu::Chat { chat_id, .. } => Some(chat_id),
            _ => None,
        }
    }

    pub(super) fn open_terminal_menu_id(&self) -> Option<&TerminalId> {
        match self.open_menu()? {
            SidebarContextMenu::Terminal { terminal_id, .. } => Some(terminal_id),
            _ => None,
        }
    }

    pub(super) fn open_remote_workspace_menu_id(&self) -> Option<(&DeviceId, &WorkspaceId)> {
        match self.open_menu()? {
            SidebarContextMenu::RemoteWorkspace {
                host_id,
                workspace_id,
                ..
            } => Some((host_id, workspace_id)),
            _ => None,
        }
    }

    pub(super) fn open_remote_new_tab_menu_id(&self) -> Option<(&DeviceId, &WorkspaceId)> {
        match self.open_menu()? {
            SidebarContextMenu::RemoteNewTab {
                host_id,
                workspace_id,
                ..
            } => Some((host_id, workspace_id)),
            _ => None,
        }
    }

    pub(super) fn open_remote_chat_menu_id(&self) -> Option<(&DeviceId, &ChatId)> {
        match self.open_menu()? {
            SidebarContextMenu::RemoteChat {
                host_id, chat_id, ..
            } => Some((host_id, chat_id)),
            _ => None,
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

    fn other_closable_tabs_info(
        &self,
        workspace_id: &WorkspaceId,
        keep: &WorkspaceTabRef,
    ) -> (WorkspaceId, String, usize) {
        let ws_name = self
            .last_slice
            .workspaces
            .iter()
            .find(|ws| &ws.id == workspace_id)
            .map(|ws| ws.name.clone())
            .unwrap_or_default();

        let others = count_closable_other_workspace_tabs(
            workspace_id,
            Some(keep),
            &self.last_slice.chats,
            &self.last_slice.terminals,
        );

        (workspace_id.clone(), ws_name, others)
    }

    fn build_chat_menu_items(
        &self,
        chat_id: &ChatId,
        display_title: &str,
        is_hibernated: bool,
        cx: &Context<Self>,
    ) -> Vec<ContextMenuItem> {
        let chat_summary = self.last_slice.chats.iter().find(|c| &c.chat_id == chat_id);
        let is_pinned = chat_summary.is_some_and(|c| c.pinned);
        let can_archive = chat_summary.is_some_and(ChatSummary::has_content);

        let chat_ws_info = chat_summary.map(|c| {
            self.other_closable_tabs_info(&c.workspace_id, &WorkspaceTabRef::Chat(chat_id.clone()))
        });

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

        let mut items = vec![
            self.menu_item(
                pin_label,
                pin_icon,
                "sidebar-chat-menu-pin",
                {
                    let id = chat_id.clone();
                    let next_pinned = !is_pinned;

                    move |this, _window, cx| {
                        let result = this
                            .store
                            .update(cx, |store, cx| store.set_chat_pinned(&id, next_pinned, cx));

                        if let Err(err) = result {
                            emit_err_toast(&this.overlays, ToastMessage::PinFailed, err, cx);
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
                    let title = display_title.to_string();
                    move |this, window, cx| {
                        this.start_inline_rename(
                            SidebarInlineEdit::Chat(id.clone()),
                            &title,
                            window,
                            cx,
                        );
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
                    move |this, window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::ForkChat {
                                chat_id: id.clone(),
                                up_to_turn: None,
                            },
                            Some(window),
                            cx,
                        );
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
                    let title = display_title.to_string();
                    move |this, _window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::HibernateOrResumeChat {
                                chat_id: id.clone(),
                                title: title.clone(),
                            },
                            None,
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
                    let title = display_title.to_string();
                    move |this, _window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::ArchiveChat {
                                chat_id: id.clone(),
                                title: title.clone(),
                            },
                            None,
                            cx,
                        );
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
                    let title = display_title.to_string();
                    move |this, _window, cx| {
                        this.dispatch_tab_close(
                            TabCloseScope::Single {
                                tab: WorkspaceTabRef::Chat(id.clone()),
                                title: title.clone(),
                            },
                            cx,
                        );
                    }
                },
                cx,
            ),
        ];

        if let Some((ws_id, ws_name, others)) = chat_ws_info
            && others > 0
        {
            let keep = WorkspaceTabRef::Chat(chat_id.clone());

            items.push(self.menu_item(
                tr!(cx, "chat.close_others"),
                IconName::X,
                "sidebar-chat-menu-close-others",
                move |this, _window, cx| {
                    this.dispatch_tab_close(
                        TabCloseScope::Others {
                            keep: keep.clone(),
                            workspace_id: ws_id.clone(),
                            workspace_name: ws_name.clone(),
                        },
                        cx,
                    );
                },
                cx,
            ));
        }

        items.extend([
            ContextMenuItem::Separator,
            self.menu_item(
                tr!(cx, "chat.delete"),
                IconName::Trash,
                "sidebar-chat-menu-delete",
                {
                    let id = chat_id.clone();
                    let title = display_title.to_string();

                    move |this, _window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::DeleteChat {
                                chat_id: id.clone(),
                                title: title.clone(),
                            },
                            None,
                            cx,
                        );
                    }
                },
                cx,
            )
            .danger(),
        ]);

        items
    }

    fn build_terminal_menu_items(
        &self,
        terminal_id: &TerminalId,
        display_title: &str,
        is_hibernated: bool,
        cx: &Context<Self>,
    ) -> Vec<ContextMenuItem> {
        let term_summary = self
            .last_slice
            .terminals
            .iter()
            .find(|t| &t.id == terminal_id);

        let title_rename = term_summary
            .and_then(|t| t.custom_title.clone())
            .unwrap_or_else(|| display_title.to_string());

        let term_ws_info = term_summary.map(|t| {
            self.other_closable_tabs_info(
                &t.workspace_id,
                &WorkspaceTabRef::Terminal(terminal_id.clone()),
            )
        });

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
                    this.start_inline_rename(
                        SidebarInlineEdit::Terminal(id.clone()),
                        &title_rename,
                        window,
                        cx,
                    );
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
                        AppActions::with_weak_workspace(
                            &this.store,
                            &this.overlays,
                            &this.workspace,
                            cx,
                        )
                        .restart_terminal(id.clone());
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
                let title = display_title.to_string();

                move |this, _window, cx| {
                    this.dispatch_lifecycle(
                        LifecycleRequest::HibernateOrResumeTerminal {
                            terminal_id: id.clone(),
                            title: title.clone(),
                        },
                        None,
                        cx,
                    );
                }
            },
            cx,
        ));

        if let Some((ws_id, ws_name, others)) = term_ws_info
            && others > 0
        {
            let keep = WorkspaceTabRef::Terminal(terminal_id.clone());

            items.push(self.menu_item(
                tr!(cx, "terminal.close_others"),
                IconName::X,
                "sidebar-terminal-menu-close-others",
                move |this, _window, cx| {
                    this.dispatch_tab_close(
                        TabCloseScope::Others {
                            keep: keep.clone(),
                            workspace_id: ws_id.clone(),
                            workspace_name: ws_name.clone(),
                        },
                        cx,
                    );
                },
                cx,
            ));
        }

        items.push(ContextMenuItem::Separator);

        items.push(
            self.menu_item(
                tr!(cx, "terminal.close_tab"),
                IconName::X,
                "sidebar-terminal-menu-close",
                {
                    let id = terminal_id.clone();
                    let title = display_title.to_string();

                    move |this, _window, cx| {
                        this.dispatch_tab_close(
                            TabCloseScope::Single {
                                tab: WorkspaceTabRef::Terminal(id.clone()),
                                title: title.clone(),
                            },
                            cx,
                        );
                    }
                },
                cx,
            )
            .danger(),
        );

        items
    }

    fn build_workspace_menu_items(
        &self,
        workspace_id: &WorkspaceId,
        name: &str,
        root_path: &str,
        cx: &Context<Self>,
    ) -> Vec<ContextMenuItem> {
        let closable_count = self.last_slice.closable_tab_count(workspace_id);
        let non_hibernated_count = self.last_slice.hibernatable_tab_count(workspace_id);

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

                    move |this, _window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::ActivateTempWorkspace {
                                workspace_id: id.clone(),
                            },
                            None,
                            cx,
                        );
                    }
                },
                cx,
            ));

            items.push(ContextMenuItem::Separator);
        }

        let ws_root_open = root_path.to_string();

        items.extend([
            self.menu_item(
                tr!(cx, "nav.new_chat"),
                IconName::Plus,
                "sidebar-ws-menu-new-chat",
                {
                    let id = workspace_id.clone();

                    move |this, window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::CreateChat {
                                workspace_id: Some(id.clone()),
                                provider_id: None,
                            },
                            Some(window),
                            cx,
                        );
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
                        this.dispatch_lifecycle(
                            LifecycleRequest::CreateTerminal {
                                workspace_id: Some(id.clone()),
                                profile_id: None,
                            },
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
            ContextMenuItem::action(open_in_file_manager_label(cx), move |_window, cx| {
                open_target(&ws_root_open, false, None, None, cx);
            })
            .with_icon(IconName::FolderOpen)
            .with_debug_selector("sidebar-ws-menu-reveal"),
            self.menu_item(
                tr!(cx, "workspace.copy_path"),
                IconName::Copy,
                "sidebar-ws-menu-copy-path",
                {
                    let root = root_path.to_string();

                    move |this, _window, cx| {
                        copy_text_with_toast(
                            &this.overlays,
                            root.clone(),
                            ToastMessage::WorkspacePathCopied,
                            None,
                            cx,
                        );
                    }
                },
                cx,
            ),
        ]);

        if !is_temporary || is_pinned {
            items.push(self.menu_item(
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
                            emit_err_toast(&this.overlays, ToastMessage::PinFailed, err, cx);
                        }
                    }
                },
                cx,
            ));
        }

        items.extend([
            self.menu_item(
                tr!(cx, "workspace.rename"),
                IconName::Pencil,
                "sidebar-ws-menu-rename",
                {
                    let id = workspace_id.clone();
                    let ws_name = name.to_string();

                    move |this, window, cx| {
                        this.start_inline_rename(
                            SidebarInlineEdit::Workspace(id.clone()),
                            &ws_name,
                            window,
                            cx,
                        );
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
                    let ws_name = name.to_string();

                    move |this, _window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::HibernateWorkspaceTabs {
                                workspace_id: id.clone(),
                                name: ws_name.clone(),
                            },
                            None,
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
                    let ws_name = name.to_string();

                    move |this, _window, cx| {
                        this.dispatch_tab_close(
                            TabCloseScope::WorkspaceAll {
                                workspace_id: id.clone(),
                                workspace_name: ws_name.clone(),
                            },
                            cx,
                        );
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
                    let ws_name = name.to_string();

                    move |this, _window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::DeleteWorkspace {
                                workspace_id: id.clone(),
                                name: ws_name.clone(),
                            },
                            None,
                            cx,
                        );
                    }
                },
                cx,
            )
            .danger(),
        ]);

        items
    }

    fn build_new_tab_menu_items(
        &self,
        workspace_id: &WorkspaceId,
        cx: &Context<Self>,
    ) -> Vec<ContextMenuItem> {
        let mut items = vec![self.menu_item(
            tr!(cx, "workspace.new_chat_tab"),
            IconName::Plus,
            "sidebar-new-tab-chat",
            {
                let id = workspace_id.clone();
                move |this, window, cx| {
                    this.dispatch_lifecycle(
                        LifecycleRequest::CreateChat {
                            workspace_id: Some(id.clone()),
                            provider_id: None,
                        },
                        Some(window),
                        cx,
                    );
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
                    .find(|profile| &profile.id == id && !profile.hidden)
            })
            .or_else(|| {
                self.last_slice
                    .terminal_profiles
                    .iter()
                    .find(|profile| !profile.hidden)
            });

        if let Some(profile) = default_profile {
            let ws_id_term = workspace_id.clone();
            let profile_id = profile.id.clone();

            items.push(
                self.menu_item(
                    profile.name.clone(),
                    terminal_profile_icon(Some(profile.icon)),
                    format!("sidebar-new-tab-terminal:{}", profile.id.as_str()),
                    move |this, _window, cx| {
                        this.dispatch_lifecycle(
                            LifecycleRequest::CreateTerminal {
                                workspace_id: Some(ws_id_term.clone()),
                                profile_id: Some(profile_id.clone()),
                            },
                            None,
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
                    this.dispatch_lifecycle(
                        LifecycleRequest::CreateTerminal {
                            workspace_id: Some(ws_id_term.clone()),
                            profile_id: None,
                        },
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

        items
    }

    fn build_remote_chat_menu_items(
        &self,
        host_id: &DeviceId,
        chat_id: &ChatId,
        display_title: &str,
        is_hibernated: bool,
        cx: &Context<Self>,
    ) -> Vec<ContextMenuItem> {
        let peer = self
            .remote_sidebar_peers
            .iter()
            .find(|p| &p.host_id == host_id);
        let chat_summary = peer.and_then(|p| p.chats.iter().find(|c| &c.chat_id == chat_id));
        let is_pinned = chat_summary.is_some_and(|c| c.pinned);
        let can_archive = chat_summary.is_some_and(|c| c.has_content());

        let other_closable_ws = peer.and_then(|p| {
            let ws_id = &chat_summary?.workspace_id;

            let others = p
                .chats
                .iter()
                .filter(|c| {
                    &c.workspace_id == ws_id
                        && c.chat_type == ChatType::Main
                        && c.lifecycle == ChatLifecycle::Open
                        && !c.pinned
                        && &c.chat_id != chat_id
                })
                .count();

            (others > 0).then(|| ws_id.clone())
        });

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

        let mut items = vec![
            self.menu_item(
                pin_label,
                pin_icon,
                "sidebar-remote-chat-menu-pin",
                {
                    let h = host_id.clone();
                    let id = chat_id.clone();
                    let next_pinned = !is_pinned;

                    move |this, _window, cx| {
                        this.run_remote_sidebar_command(
                            h.clone(),
                            RemoteCommand::ChatSetPinned {
                                chat_id: id.clone(),
                                pinned: next_pinned,
                            },
                            cx,
                        );
                    }
                },
                cx,
            ),
            self.menu_item(
                tr!(cx, "chat.rename"),
                IconName::Pencil,
                "sidebar-remote-chat-menu-rename",
                {
                    let h = host_id.clone();
                    let id = chat_id.clone();
                    let title = display_title.to_string();

                    move |this, window, cx| {
                        this.start_inline_rename(
                            SidebarInlineEdit::RemoteChat {
                                host_id: h.clone(),
                                chat_id: id.clone(),
                            },
                            &title,
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ),
            self.menu_item(
                tr!(cx, "chat.fork"),
                IconName::GitFork,
                "sidebar-remote-chat-menu-fork",
                {
                    let h = host_id.clone();
                    let id = chat_id.clone();

                    move |this, _window, cx| {
                        this.fork_remote_chat(h.clone(), id.clone(), cx);
                    }
                },
                cx,
            ),
            self.menu_item(
                hib_label,
                hib_icon,
                "sidebar-remote-chat-menu-hibernate",
                {
                    let h = host_id.clone();
                    let id = chat_id.clone();

                    move |this, _window, cx| {
                        let cmd = if is_hibernated {
                            RemoteCommand::ChatLoad {
                                chat_id: id.clone(),
                            }
                        } else {
                            RemoteCommand::ChatHibernate {
                                chat_id: id.clone(),
                            }
                        };
                        this.run_remote_sidebar_command(h.clone(), cmd, cx);
                    }
                },
                cx,
            ),
            self.menu_item(
                tr!(cx, "chat.archive"),
                IconName::Archive,
                "sidebar-remote-chat-menu-archive",
                {
                    let h = host_id.clone();
                    let id = chat_id.clone();

                    move |this, _window, cx| {
                        this.run_remote_sidebar_command(
                            h.clone(),
                            RemoteCommand::ChatArchive {
                                chat_id: id.clone(),
                            },
                            cx,
                        );
                    }
                },
                cx,
            )
            .disabled(!can_archive),
            self.menu_item(
                tr!(cx, "chat.close_tab"),
                IconName::X,
                "sidebar-remote-chat-menu-close",
                {
                    let h = host_id.clone();
                    let id = chat_id.clone();

                    move |this, _window, cx| {
                        this.run_remote_sidebar_command(
                            h.clone(),
                            RemoteCommand::ChatClose {
                                chat_id: id.clone(),
                            },
                            cx,
                        );
                    }
                },
                cx,
            ),
        ];

        if let Some(ws_id) = other_closable_ws {
            let h = host_id.clone();
            let keep_id = chat_id.clone();

            items.push(self.menu_item(
                tr!(cx, "chat.close_others"),
                IconName::X,
                "sidebar-remote-chat-menu-close-others",
                move |this, _window, cx| {
                    this.run_remote_sidebar_command(
                        h.clone(),
                        RemoteCommand::WorkspaceCloseTabs {
                            workspace_id: ws_id.clone(),
                            keep_chat_id: Some(keep_id.clone()),
                        },
                        cx,
                    );
                },
                cx,
            ));
        }

        items.extend([
            ContextMenuItem::Separator,
            self.menu_item(
                tr!(cx, "chat.delete"),
                IconName::Trash,
                "sidebar-remote-chat-menu-delete",
                {
                    let h = host_id.clone();
                    let id = chat_id.clone();
                    let title = display_title.to_string();

                    move |this, _window, cx| {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.open_remote_delete_chat_confirm(
                                h.clone(),
                                id.clone(),
                                title.clone(),
                                cx,
                            );
                        });
                    }
                },
                cx,
            )
            .danger(),
        ]);

        items
    }

    fn build_remote_workspace_menu_items(
        &self,
        host_id: &DeviceId,
        workspace_id: &WorkspaceId,
        name: &str,
        root_path: &str,
        cx: &Context<Self>,
    ) -> Vec<ContextMenuItem> {
        let peer = self
            .remote_sidebar_peers
            .iter()
            .find(|p| &p.host_id == host_id);
        let ws_meta = peer.and_then(|p| p.workspaces.iter().find(|w| &w.id == workspace_id));
        let is_pinned = ws_meta.is_some_and(|w| w.pinned);
        let is_temporary = ws_meta.is_some_and(|w| w.temporary);
        let default_provider = self.remote_peer_default_provider(host_id, workspace_id);

        let (closable_count, non_hibernated_count) = peer.map_or((0, 0), |p| {
            let mut closable = 0usize;
            let mut non_hib = 0usize;

            for chat in &p.chats {
                if &chat.workspace_id == workspace_id
                    && chat.chat_type == ChatType::Main
                    && chat.lifecycle == ChatLifecycle::Open
                {
                    if !chat.pinned {
                        closable += 1;
                    }
                    if !chat.is_hibernated {
                        non_hib += 1;
                    }
                }
            }

            (closable, non_hib)
        });

        let (pin_label, pin_icon) = if is_pinned {
            (tr!(cx, "workspace.unpin"), IconName::PinOff)
        } else {
            (tr!(cx, "workspace.pin"), IconName::Pin)
        };

        let mut items = vec![
            self.menu_item(
                tr!(cx, "nav.new_chat"),
                IconName::Plus,
                "sidebar-remote-ws-menu-new-chat",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();
                    let prov = default_provider.clone();

                    move |this, _window, cx| {
                        if let Some(provider_id) = prov.clone() {
                            this.create_remote_workspace_chat(
                                h.clone(),
                                ws_id.clone(),
                                provider_id,
                                cx,
                            );
                        }
                    }
                },
                cx,
            )
            .disabled(default_provider.is_none()),
            self.menu_item(
                tr!(cx, "workspace.history"),
                IconName::History,
                "sidebar-remote-ws-menu-history",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();

                    move |this, _window, cx| {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.open_remote_project_history(h.clone(), ws_id.clone(), cx);
                        });
                    }
                },
                cx,
            ),
            ContextMenuItem::Separator,
            self.menu_item(
                tr!(cx, "workspace.copy_path"),
                IconName::Copy,
                "sidebar-remote-ws-menu-copy-path",
                {
                    let path = root_path.to_string();

                    move |this, _window, cx| {
                        copy_text_with_toast(
                            &this.overlays,
                            path.clone(),
                            ToastMessage::WorkspacePathCopied,
                            None,
                            cx,
                        );
                    }
                },
                cx,
            ),
        ];

        if !is_temporary {
            items.push(self.menu_item(
                pin_label,
                pin_icon,
                "sidebar-remote-ws-menu-pin",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();
                    let next_pinned = !is_pinned;

                    move |this, _window, cx| {
                        this.run_remote_sidebar_command(
                            h.clone(),
                            RemoteCommand::WorkspaceUpdate {
                                workspace_id: ws_id.clone(),
                                name: None,
                                default_provider_id: None,
                                pinned: Some(next_pinned),
                            },
                            cx,
                        );
                    }
                },
                cx,
            ));
        }

        items.extend([
            self.menu_item(
                tr!(cx, "workspace.rename"),
                IconName::Pencil,
                "sidebar-remote-ws-menu-rename",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();
                    let ws_name = name.to_string();

                    move |this, window, cx| {
                        this.start_inline_rename(
                            SidebarInlineEdit::RemoteWorkspace {
                                host_id: h.clone(),
                                workspace_id: ws_id.clone(),
                            },
                            &ws_name,
                            window,
                            cx,
                        );
                    }
                },
                cx,
            ),
            ContextMenuItem::Separator,
            self.menu_item(
                tr!(cx, "workspace.hibernate_all"),
                IconName::Moon,
                "sidebar-remote-ws-menu-hibernate-all",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();

                    move |this, _window, cx| {
                        this.run_remote_sidebar_command(
                            h.clone(),
                            RemoteCommand::WorkspaceHibernateAll {
                                workspace_id: ws_id.clone(),
                            },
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
                "sidebar-remote-ws-menu-close-all",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();

                    move |this, _window, cx| {
                        this.run_remote_sidebar_command(
                            h.clone(),
                            RemoteCommand::WorkspaceCloseTabs {
                                workspace_id: ws_id.clone(),
                                keep_chat_id: None,
                            },
                            cx,
                        );
                    }
                },
                cx,
            )
            .disabled(closable_count == 0),
            ContextMenuItem::Separator,
            self.menu_item(
                tr!(cx, "common.delete"),
                IconName::Trash,
                "sidebar-remote-ws-menu-delete",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();
                    let ws_name = name.to_string();

                    move |this, _window, cx| {
                        this.overlays.update(cx, |overlays, cx| {
                            overlays.open_remote_delete_workspace_confirm(
                                h.clone(),
                                ws_id.clone(),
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

        items
    }

    fn build_remote_new_tab_menu_items(
        &self,
        host_id: &DeviceId,
        workspace_id: &WorkspaceId,
        cx: &Context<Self>,
    ) -> Vec<ContextMenuItem> {
        let default_provider = self.remote_peer_default_provider(host_id, workspace_id);

        vec![
            self.menu_item(
                tr!(cx, "workspace.new_chat_tab"),
                IconName::Plus,
                "sidebar-remote-new-tab-chat",
                {
                    let h = host_id.clone();
                    let ws_id = workspace_id.clone();
                    let prov = default_provider.clone();

                    move |this, _window, cx| {
                        if let Some(provider_id) = prov.clone() {
                            this.create_remote_workspace_chat(
                                h.clone(),
                                ws_id.clone(),
                                provider_id,
                                cx,
                            );
                        }
                    }
                },
                cx,
            )
            .disabled(default_provider.is_none()),
            self.menu_item(
                tr!(cx, "terminal.default_title"),
                IconName::Terminal,
                "sidebar-remote-new-tab-terminal",
                |_this, _window, _cx| {},
                cx,
            )
            .disabled(true),
        ]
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
            } => (
                "sidebar-chat-context-menu",
                *anchor,
                self.build_chat_menu_items(chat_id, display_title, *hibernated, cx),
            ),
            SidebarContextMenu::Terminal {
                terminal_id,
                display_title,
                hibernated,
                anchor,
            } => (
                "sidebar-terminal-context-menu",
                *anchor,
                self.build_terminal_menu_items(terminal_id, display_title, *hibernated, cx),
            ),
            SidebarContextMenu::Workspace {
                workspace_id,
                name,
                root_path,
                anchor,
            } => (
                "sidebar-ws-context-menu",
                *anchor,
                self.build_workspace_menu_items(workspace_id, name, root_path, cx),
            ),
            SidebarContextMenu::NewTab {
                workspace_id,
                anchor,
            } => (
                "sidebar-new-tab-menu",
                *anchor,
                self.build_new_tab_menu_items(workspace_id, cx),
            ),
            SidebarContextMenu::RemoteChat {
                host_id,
                chat_id,
                display_title,
                hibernated,
                anchor,
            } => (
                "sidebar-remote-chat-context-menu",
                *anchor,
                self.build_remote_chat_menu_items(host_id, chat_id, display_title, *hibernated, cx),
            ),
            SidebarContextMenu::RemoteWorkspace {
                host_id,
                workspace_id,
                name,
                root_path,
                anchor,
            } => (
                "sidebar-remote-ws-context-menu",
                *anchor,
                self.build_remote_workspace_menu_items(host_id, workspace_id, name, root_path, cx),
            ),
            SidebarContextMenu::RemoteNewTab {
                host_id,
                workspace_id,
                anchor,
            } => (
                "sidebar-remote-new-tab-menu",
                *anchor,
                self.build_remote_new_tab_menu_items(host_id, workspace_id, cx),
            ),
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
