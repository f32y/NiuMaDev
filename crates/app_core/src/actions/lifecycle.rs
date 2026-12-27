//! Pure lifecycle action planning across chats, terminals, drawers, right sidebar,
//! workspaces, side chats, and forks.

use nmd_base::id::{BotId, ChatId, ProviderId, TerminalId, TerminalProfileId, WorkspaceId};
use nmd_protocol::chat::{BlobRef, FileReference, RewindCapabilities, RewindScope};

use crate::actions::tab_close::{
    bound_drawer_is_busy_or_spawning, close_confirm_tone, summarize_busy_tabs,
};
use crate::actions::{ConfirmKind, ConfirmSpec, ConfirmToneSpec};
use crate::right_panel::SideChatEntry;
use crate::shell_models::{
    ChatSummary, TerminalSummary, count_hibernatable_workspace_tabs, is_chat_busy,
};

/// Keyboard focus synchronization decision after toggling the auxiliary right sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RightSidebarFocusAction {
    None,
    FocusSideInput,
    FocusComposer { allow_when_find_open: bool },
    PreserveDrawerFocus,
}

/// Incoming lifecycle request from any desktop entry surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleRequest {
    CreateChat {
        workspace_id: Option<WorkspaceId>,
        provider_id: Option<ProviderId>,
    },
    CreateTerminal {
        workspace_id: Option<WorkspaceId>,
        profile_id: Option<TerminalProfileId>,
    },
    ArchiveChat {
        chat_id: ChatId,
        title: String,
    },
    HibernateOrResumeChat {
        chat_id: ChatId,
        title: String,
    },
    ResumeChat {
        chat_id: ChatId,
    },
    HibernateOrResumeTerminal {
        terminal_id: TerminalId,
        title: String,
    },
    ResumeTerminal {
        terminal_id: TerminalId,
    },
    ResetChat {
        chat_id: ChatId,
    },
    HibernateWorkspaceTabs {
        workspace_id: WorkspaceId,
        name: String,
    },
    DeleteChat {
        chat_id: ChatId,
        title: String,
    },
    DeleteWorkspace {
        workspace_id: WorkspaceId,
        name: String,
    },
    DeleteBot {
        bot_id: BotId,
        name: String,
    },
    DeleteSideChat {
        parent_chat_id: ChatId,
        side_chat_id: ChatId,
        title: String,
    },
    ToggleTerminalDrawer {
        chat_id: ChatId,
        right_panel_maximized: bool,
    },
    ToggleRightSidebar {
        chat_id: ChatId,
        is_open: bool,
        has_open_tabs: bool,
        bot_id: Option<BotId>,
        focus_in_right: bool,
        focus_in_drawer: bool,
    },
    ActivateTempWorkspace {
        workspace_id: WorkspaceId,
    },
    ForkChat {
        chat_id: ChatId,
        up_to_turn: Option<u32>,
    },
    ForkTurn {
        chat_id: ChatId,
        turn: u32,
        preview: Option<String>,
        is_latest_turn: bool,
    },
    RewindTurn {
        chat_id: ChatId,
        turn: u32,
        preview: Option<String>,
        capabilities: RewindCapabilities,
    },
    CacheExpiredSend {
        chat_id: ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
        elapsed_ms: u64,
        ttl_minutes: u32,
    },
}

/// Concrete lifecycle effect executed immediately or after user confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecycleEffect {
    CreateChat {
        workspace_id: Option<WorkspaceId>,
        provider_id: Option<ProviderId>,
        focus_composer: bool,
    },
    CreateTerminal {
        workspace_id: Option<WorkspaceId>,
        profile_id: Option<TerminalProfileId>,
    },
    ArchiveChat {
        chat_id: ChatId,
    },
    HibernateChat {
        chat_id: ChatId,
    },
    ResumeChat {
        chat_id: ChatId,
    },
    HibernateTerminal {
        terminal_id: TerminalId,
    },
    ResumeTerminal {
        terminal_id: TerminalId,
    },
    ResetChat {
        chat_id: ChatId,
    },
    HibernateWorkspaceTabs {
        workspace_id: WorkspaceId,
    },
    DeleteChat {
        chat_id: ChatId,
    },
    DeleteWorkspace {
        workspace_id: WorkspaceId,
        delete_data: bool,
    },
    DeleteBot {
        bot_id: BotId,
        remove_home_dir: bool,
    },
    DeleteSideChat {
        parent_chat_id: ChatId,
        side_chat_id: ChatId,
    },
    ToggleTerminalDrawer {
        chat_id: ChatId,
        unmaximize_right_panel: bool,
    },
    ToggleRightSidebar {
        chat_id: ChatId,
        next_open: bool,
        auto_open_bot_id: Option<BotId>,
        focus: RightSidebarFocusAction,
    },
    ActivateTempWorkspace {
        workspace_id: WorkspaceId,
    },
    ForkChat {
        chat_id: ChatId,
        up_to_turn: Option<u32>,
        focus_composer: bool,
    },
    RewindTurn {
        chat_id: ChatId,
        turn: u32,
        scope: RewindScope,
    },
    SubmitCacheExpiredPrompt {
        chat_id: ChatId,
        text: String,
        attachments: Vec<BlobRef>,
        references: Vec<FileReference>,
        steer: bool,
    },
}

/// Planned outcome for a lifecycle request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LifecyclePlan {
    NoOp,
    OpenAddWorkspace,
    Confirm(ConfirmSpec<LifecycleEffect>),
    Execute(LifecycleEffect),
}

fn busy_confirm_or_execute(
    is_busy: bool,
    has_busy_terminal: bool,
    kind: ConfirmKind,
    effect: LifecycleEffect,
) -> LifecyclePlan {
    if is_busy {
        LifecyclePlan::Confirm(ConfirmSpec {
            kind,
            tone: close_confirm_tone(has_busy_terminal, true),
            allow_dont_ask_again: false,
            effect,
        })
    } else {
        LifecyclePlan::Execute(effect)
    }
}

/// Evaluates a lifecycle request against current chats, terminals, side chats, and workspaces.
pub fn plan_lifecycle(
    req: LifecycleRequest,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
    side_chats: &[SideChatEntry],
    has_any_workspace: bool,
) -> LifecyclePlan {
    match req {
        LifecycleRequest::CreateChat {
            workspace_id,
            provider_id,
        } => {
            if !has_any_workspace {
                return LifecyclePlan::OpenAddWorkspace;
            }

            LifecyclePlan::Execute(LifecycleEffect::CreateChat {
                workspace_id,
                provider_id,
                focus_composer: true,
            })
        }
        LifecycleRequest::CreateTerminal {
            workspace_id,
            profile_id,
        } => {
            if !has_any_workspace {
                return LifecyclePlan::OpenAddWorkspace;
            }

            LifecyclePlan::Execute(LifecycleEffect::CreateTerminal {
                workspace_id,
                profile_id,
            })
        }
        LifecycleRequest::ArchiveChat { chat_id, title } => {
            let Some(chat) = chats
                .iter()
                .find(|e| e.chat_id == chat_id && e.has_content())
            else {
                return LifecyclePlan::NoOp;
            };

            let has_busy_drawer = bound_drawer_is_busy_or_spawning(&chat_id, terminals);

            busy_confirm_or_execute(
                is_chat_busy(chat) || has_busy_drawer,
                has_busy_drawer,
                ConfirmKind::ArchiveChat {
                    title,
                    has_busy_drawer,
                },
                LifecycleEffect::ArchiveChat { chat_id },
            )
        }
        LifecycleRequest::HibernateOrResumeChat { chat_id, title } => {
            let Some(chat) = chats.iter().find(|e| e.chat_id == chat_id) else {
                return LifecyclePlan::NoOp;
            };
            if chat.hibernated {
                return LifecyclePlan::Execute(LifecycleEffect::ResumeChat { chat_id });
            }

            let has_busy_drawer = bound_drawer_is_busy_or_spawning(&chat_id, terminals);

            busy_confirm_or_execute(
                is_chat_busy(chat) || has_busy_drawer,
                has_busy_drawer,
                ConfirmKind::HibernateChat {
                    title,
                    has_busy_drawer,
                },
                LifecycleEffect::HibernateChat { chat_id },
            )
        }
        LifecycleRequest::ResumeChat { chat_id } => {
            if chats.iter().any(|e| e.chat_id == chat_id && e.hibernated) {
                LifecyclePlan::Execute(LifecycleEffect::ResumeChat { chat_id })
            } else {
                LifecyclePlan::NoOp
            }
        }
        LifecycleRequest::HibernateOrResumeTerminal { terminal_id, title } => {
            let Some(term) = terminals.iter().find(|e| e.id == terminal_id) else {
                return LifecyclePlan::NoOp;
            };
            if term.is_hibernated() {
                return LifecyclePlan::Execute(LifecycleEffect::ResumeTerminal { terminal_id });
            }

            let busy = term.is_busy_or_spawning();

            busy_confirm_or_execute(
                busy,
                busy,
                ConfirmKind::HibernateTerminal { title },
                LifecycleEffect::HibernateTerminal { terminal_id },
            )
        }
        LifecycleRequest::ResumeTerminal { terminal_id } => {
            if terminals
                .iter()
                .any(|e| e.id == terminal_id && e.is_hibernated())
            {
                LifecyclePlan::Execute(LifecycleEffect::ResumeTerminal { terminal_id })
            } else {
                LifecyclePlan::NoOp
            }
        }
        LifecycleRequest::ResetChat { chat_id } => {
            if chats.iter().any(|e| e.chat_id == chat_id) {
                LifecyclePlan::Execute(LifecycleEffect::ResetChat { chat_id })
            } else {
                LifecyclePlan::NoOp
            }
        }
        LifecycleRequest::HibernateWorkspaceTabs { workspace_id, name } => {
            let non_hibernated = count_hibernatable_workspace_tabs(&workspace_id, chats, terminals);

            if non_hibernated == 0 {
                return LifecyclePlan::NoOp;
            }

            let summary = summarize_busy_tabs(chats, terminals, Some(&workspace_id), false, true);

            busy_confirm_or_execute(
                summary.busy_tab_count > 0,
                summary.has_busy_terminal,
                ConfirmKind::HibernateWorkspaceChats {
                    name,
                    busy_count: summary.busy_tab_count,
                    has_busy_terminal: summary.has_busy_terminal,
                },
                LifecycleEffect::HibernateWorkspaceTabs { workspace_id },
            )
        }
        LifecycleRequest::DeleteChat { chat_id, title } => {
            let has_busy_drawer = bound_drawer_is_busy_or_spawning(&chat_id, terminals);

            let is_busy = chats
                .iter()
                .find(|e| e.chat_id == chat_id)
                .is_some_and(is_chat_busy)
                || has_busy_drawer;

            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteChat {
                    title,
                    is_busy,
                    has_busy_drawer,
                },
                tone: ConfirmToneSpec::Danger,
                allow_dont_ask_again: false,
                effect: LifecycleEffect::DeleteChat { chat_id },
            })
        }
        LifecycleRequest::DeleteWorkspace { workspace_id, name } => {
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteWorkspace { name },
                tone: ConfirmToneSpec::Danger,
                allow_dont_ask_again: false,
                effect: LifecycleEffect::DeleteWorkspace {
                    workspace_id,
                    delete_data: false,
                },
            })
        }
        LifecycleRequest::DeleteBot { bot_id, name } => LifecyclePlan::Confirm(ConfirmSpec {
            kind: ConfirmKind::DeleteBot { name },
            tone: ConfirmToneSpec::Danger,
            allow_dont_ask_again: false,
            effect: LifecycleEffect::DeleteBot {
                bot_id,
                remove_home_dir: false,
            },
        }),
        LifecycleRequest::DeleteSideChat {
            parent_chat_id,
            side_chat_id,
            title,
        } => {
            let Some(entry) = side_chats.iter().find(|e| e.chat_id == side_chat_id) else {
                return LifecyclePlan::NoOp;
            };

            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteSideChat {
                    title,
                    is_busy: entry.phase.is_working(),
                },
                tone: ConfirmToneSpec::Danger,
                allow_dont_ask_again: false,
                effect: LifecycleEffect::DeleteSideChat {
                    parent_chat_id,
                    side_chat_id,
                },
            })
        }
        LifecycleRequest::ToggleTerminalDrawer {
            chat_id,
            right_panel_maximized,
        } => {
            if !chats.iter().any(|e| e.chat_id == chat_id && !e.hibernated) {
                return LifecyclePlan::NoOp;
            }

            LifecyclePlan::Execute(LifecycleEffect::ToggleTerminalDrawer {
                chat_id,
                unmaximize_right_panel: right_panel_maximized,
            })
        }
        LifecycleRequest::ToggleRightSidebar {
            chat_id,
            is_open,
            has_open_tabs,
            bot_id,
            focus_in_right,
            focus_in_drawer,
        } => {
            let next_open = !is_open;
            let auto_open_bot_id = (next_open && !has_open_tabs).then_some(bot_id).flatten();

            let focus = if next_open {
                if auto_open_bot_id.is_some() {
                    RightSidebarFocusAction::None
                } else {
                    RightSidebarFocusAction::FocusSideInput
                }
            } else if focus_in_right {
                RightSidebarFocusAction::FocusComposer {
                    allow_when_find_open: true,
                }
            } else if focus_in_drawer {
                RightSidebarFocusAction::PreserveDrawerFocus
            } else {
                RightSidebarFocusAction::FocusComposer {
                    allow_when_find_open: false,
                }
            };

            LifecyclePlan::Execute(LifecycleEffect::ToggleRightSidebar {
                chat_id,
                next_open,
                auto_open_bot_id,
                focus,
            })
        }
        LifecycleRequest::ActivateTempWorkspace { workspace_id } => {
            LifecyclePlan::Execute(LifecycleEffect::ActivateTempWorkspace { workspace_id })
        }
        LifecycleRequest::ForkChat {
            chat_id,
            up_to_turn,
        } => LifecyclePlan::Execute(LifecycleEffect::ForkChat {
            chat_id,
            up_to_turn,
            focus_composer: true,
        }),
        LifecycleRequest::ForkTurn {
            chat_id,
            turn,
            preview,
            is_latest_turn,
        } => LifecyclePlan::Confirm(ConfirmSpec {
            kind: ConfirmKind::ForkTurn {
                turn,
                preview,
                is_latest_turn,
            },
            tone: ConfirmToneSpec::Neutral,
            allow_dont_ask_again: false,
            effect: LifecycleEffect::ForkChat {
                chat_id,
                up_to_turn: Some(turn),
                focus_composer: true,
            },
        }),
        LifecycleRequest::RewindTurn {
            chat_id,
            turn,
            preview,
            capabilities,
        } => {
            let scope = capabilities
                .default_scope()
                .unwrap_or(RewindScope::ConversationOnly);

            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::RewindTurn {
                    turn,
                    preview,
                    capabilities,
                },
                tone: ConfirmToneSpec::Danger,
                allow_dont_ask_again: false,
                effect: LifecycleEffect::RewindTurn {
                    chat_id,
                    turn,
                    scope,
                },
            })
        }
        LifecycleRequest::CacheExpiredSend {
            chat_id,
            text,
            attachments,
            references,
            steer,
            elapsed_ms,
            ttl_minutes,
        } => LifecyclePlan::Confirm(ConfirmSpec {
            kind: ConfirmKind::CacheExpiredSend {
                elapsed_ms,
                ttl_minutes,
            },
            tone: ConfirmToneSpec::Warning,
            allow_dont_ask_again: false,
            effect: LifecycleEffect::SubmitCacheExpiredPrompt {
                chat_id,
                text,
                attachments,
                references,
                steer,
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{BotId, ChatId, ProviderId, TerminalId, WorkspaceId};
    use nmd_protocol::chat::ChatPhase;
    use nmd_protocol::provider::ProviderType;
    use nmd_storage::records::TerminalPlacement;

    use super::*;
    use crate::shell_models::{ChatActivitySummary, TerminalRuntimeState};

    fn make_chat(
        id: &str,
        ws: &str,
        phase: ChatPhase,
        hibernated: bool,
        has_content: bool,
    ) -> ChatSummary {
        ChatSummary {
            chat_id: ChatId::from(id),
            workspace_id: WorkspaceId::from(ws),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp".to_string(),
            auto_title: id.to_string(),
            title: id.to_string(),
            has_custom_title: false,
            phase,
            hibernated,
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
            last_activity_at_ms: has_content.then_some(1),
            bot_id: None,
            persisted: true,
        }
    }

    fn make_terminal(
        id: &str,
        ws: &str,
        placement: TerminalPlacement,
        busy: bool,
        state: TerminalRuntimeState,
        hibernated: bool,
    ) -> TerminalSummary {
        TerminalSummary {
            id: TerminalId::from(id),
            workspace_id: WorkspaceId::from(ws),
            placement,
            profile_id: None,
            cwd: "/tmp".to_string(),
            shell: "/bin/zsh".to_string(),
            title: id.to_string(),
            custom_title: None,
            hibernated,
            state,
            busy,
            uses_conpty: false,
            cols: 80,
            rows: 24,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    fn make_side_chat(id: &str, parent: &str, phase: ChatPhase) -> SideChatEntry {
        SideChatEntry {
            chat_id: ChatId::from(id),
            parent_chat_id: ChatId::from(parent),
            workspace_id: WorkspaceId::from("ws-1"),
            provider_id: ProviderId::from("claude"),
            provider_type: ProviderType::Claude,
            cwd: "/tmp".to_string(),
            title: id.to_string(),
            custom_title: None,
            forked_from_turn: Some(1),
            forked_from_item_id: None,
            phase,
            created_at_ms: 1,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn archive_and_hibernate_chat_check_bound_busy_drawer() {
        let chats = vec![make_chat("c1", "ws-1", ChatPhase::Ready, false, true)];

        let terminals = vec![make_terminal(
            "d1",
            "ws-1",
            TerminalPlacement::ChatDrawer {
                chat_id: ChatId::from("c1"),
                open: true,
            },
            true,
            TerminalRuntimeState::Running,
            false,
        )];

        let archive_plan = plan_lifecycle(
            LifecycleRequest::ArchiveChat {
                chat_id: ChatId::from("c1"),
                title: "Chat 1".to_string(),
            },
            &chats,
            &terminals,
            &[],
            true,
        );

        let LifecyclePlan::Confirm(archive_spec) = archive_plan else {
            panic!("expected archive confirmation for busy bound drawer");
        };

        assert_eq!(archive_spec.tone, ConfirmToneSpec::Danger);
        assert!(matches!(
            archive_spec.kind,
            ConfirmKind::ArchiveChat {
                has_busy_drawer: true,
                ..
            }
        ));

        let hibernate_plan = plan_lifecycle(
            LifecycleRequest::HibernateOrResumeChat {
                chat_id: ChatId::from("c1"),
                title: "Chat 1".to_string(),
            },
            &chats,
            &terminals,
            &[],
            true,
        );

        let LifecyclePlan::Confirm(hib_spec) = hibernate_plan else {
            panic!("expected hibernate confirmation for busy bound drawer");
        };

        assert_eq!(hib_spec.tone, ConfirmToneSpec::Danger);
        assert!(matches!(
            hib_spec.kind,
            ConfirmKind::HibernateChat {
                has_busy_drawer: true,
                ..
            }
        ));
    }

    #[test]
    fn hibernate_terminal_confirms_only_when_busy_or_spawning() {
        let idle_term = make_terminal(
            "t-idle",
            "ws-1",
            TerminalPlacement::WorkspaceTab,
            false,
            TerminalRuntimeState::Running,
            false,
        );

        let busy_term = make_terminal(
            "t-busy",
            "ws-1",
            TerminalPlacement::WorkspaceTab,
            true,
            TerminalRuntimeState::Running,
            false,
        );
        let terms = vec![idle_term, busy_term];

        let idle_plan = plan_lifecycle(
            LifecycleRequest::HibernateOrResumeTerminal {
                terminal_id: TerminalId::from("t-idle"),
                title: "Idle".to_string(),
            },
            &[],
            &terms,
            &[],
            true,
        );

        assert_eq!(
            idle_plan,
            LifecyclePlan::Execute(LifecycleEffect::HibernateTerminal {
                terminal_id: TerminalId::from("t-idle"),
            })
        );

        let busy_plan = plan_lifecycle(
            LifecycleRequest::HibernateOrResumeTerminal {
                terminal_id: TerminalId::from("t-busy"),
                title: "Busy".to_string(),
            },
            &[],
            &terms,
            &[],
            true,
        );

        assert!(matches!(
            busy_plan,
            LifecyclePlan::Confirm(ConfirmSpec {
                tone: ConfirmToneSpec::Danger,
                kind: ConfirmKind::HibernateTerminal { .. },
                ..
            })
        ));
    }

    #[test]
    fn delete_side_chat_always_confirms_and_tracks_busy_state() {
        let side_chats = vec![
            make_side_chat("s-idle", "c1", ChatPhase::Ready),
            make_side_chat("s-busy", "c1", ChatPhase::Prompting),
        ];

        let idle = plan_lifecycle(
            LifecycleRequest::DeleteSideChat {
                parent_chat_id: ChatId::from("c1"),
                side_chat_id: ChatId::from("s-idle"),
                title: "Idle side".to_string(),
            },
            &[],
            &[],
            &side_chats,
            true,
        );

        assert!(matches!(
            idle,
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteSideChat { is_busy: false, .. },
                tone: ConfirmToneSpec::Danger,
                ..
            })
        ));

        let busy = plan_lifecycle(
            LifecycleRequest::DeleteSideChat {
                parent_chat_id: ChatId::from("c1"),
                side_chat_id: ChatId::from("s-busy"),
                title: "Busy side".to_string(),
            },
            &[],
            &[],
            &side_chats,
            true,
        );

        assert!(matches!(
            busy,
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteSideChat { is_busy: true, .. },
                tone: ConfirmToneSpec::Danger,
                ..
            })
        ));
    }

    #[test]
    fn toggle_drawer_unmaximizes_right_panel_and_toggle_right_sidebar_unifies_bot_and_focus() {
        let chats = vec![make_chat("c1", "ws-1", ChatPhase::Ready, false, false)];

        let drawer = plan_lifecycle(
            LifecycleRequest::ToggleTerminalDrawer {
                chat_id: ChatId::from("c1"),
                right_panel_maximized: true,
            },
            &chats,
            &[],
            &[],
            true,
        );

        assert_eq!(
            drawer,
            LifecyclePlan::Execute(LifecycleEffect::ToggleTerminalDrawer {
                chat_id: ChatId::from("c1"),
                unmaximize_right_panel: true,
            })
        );

        let open_with_bot = plan_lifecycle(
            LifecycleRequest::ToggleRightSidebar {
                chat_id: ChatId::from("c1"),
                is_open: false,
                has_open_tabs: false,
                bot_id: Some(BotId::from("b1")),
                focus_in_right: false,
                focus_in_drawer: false,
            },
            &chats,
            &[],
            &[],
            true,
        );

        assert_eq!(
            open_with_bot,
            LifecyclePlan::Execute(LifecycleEffect::ToggleRightSidebar {
                chat_id: ChatId::from("c1"),
                next_open: true,
                auto_open_bot_id: Some(BotId::from("b1")),
                focus: RightSidebarFocusAction::None,
            })
        );

        let close_preserve_drawer = plan_lifecycle(
            LifecycleRequest::ToggleRightSidebar {
                chat_id: ChatId::from("c1"),
                is_open: true,
                has_open_tabs: true,
                bot_id: None,
                focus_in_right: false,
                focus_in_drawer: true,
            },
            &chats,
            &[],
            &[],
            true,
        );

        assert_eq!(
            close_preserve_drawer,
            LifecyclePlan::Execute(LifecycleEffect::ToggleRightSidebar {
                chat_id: ChatId::from("c1"),
                next_open: false,
                auto_open_bot_id: None,
                focus: RightSidebarFocusAction::PreserveDrawerFocus,
            })
        );
    }

    #[test]
    fn create_chat_and_terminal_redirect_when_no_workspace_exists() {
        assert_eq!(
            plan_lifecycle(
                LifecycleRequest::CreateChat {
                    workspace_id: None,
                    provider_id: None,
                },
                &[],
                &[],
                &[],
                false,
            ),
            LifecyclePlan::OpenAddWorkspace
        );
        assert_eq!(
            plan_lifecycle(
                LifecycleRequest::CreateTerminal {
                    workspace_id: None,
                    profile_id: None,
                },
                &[],
                &[],
                &[],
                false,
            ),
            LifecyclePlan::OpenAddWorkspace
        );
    }

    #[test]
    fn delete_chat_detects_busy_chat_busy_drawer_and_allows_history_records() {
        let chats = vec![
            make_chat("c-busy", "ws-1", ChatPhase::Prompting, false, true),
            make_chat("c-drawer", "ws-1", ChatPhase::Ready, false, true),
        ];

        let terminals = vec![make_terminal(
            "d1",
            "ws-1",
            TerminalPlacement::ChatDrawer {
                chat_id: ChatId::from("c-drawer"),
                open: true,
            },
            true,
            TerminalRuntimeState::Running,
            false,
        )];

        let busy_chat = plan_lifecycle(
            LifecycleRequest::DeleteChat {
                chat_id: ChatId::from("c-busy"),
                title: "Busy".to_string(),
            },
            &chats,
            &terminals,
            &[],
            true,
        );

        assert!(matches!(
            busy_chat,
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteChat {
                    is_busy: true,
                    has_busy_drawer: false,
                    ..
                },
                tone: ConfirmToneSpec::Danger,
                effect: LifecycleEffect::DeleteChat { .. },
                ..
            })
        ));

        let busy_drawer = plan_lifecycle(
            LifecycleRequest::DeleteChat {
                chat_id: ChatId::from("c-drawer"),
                title: "Drawer".to_string(),
            },
            &chats,
            &terminals,
            &[],
            true,
        );

        assert!(matches!(
            busy_drawer,
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteChat {
                    is_busy: true,
                    has_busy_drawer: true,
                    ..
                },
                tone: ConfirmToneSpec::Danger,
                ..
            })
        ));

        let archived = plan_lifecycle(
            LifecycleRequest::DeleteChat {
                chat_id: ChatId::from("c-archived"),
                title: "Archived".to_string(),
            },
            &chats,
            &terminals,
            &[],
            true,
        );

        assert!(matches!(
            archived,
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::DeleteChat {
                    is_busy: false,
                    has_busy_drawer: false,
                    ..
                },
                tone: ConfirmToneSpec::Danger,
                ..
            })
        ));
    }

    #[test]
    fn destructive_and_turn_requests_plan_expected_confirmations_and_effects() {
        let chats = vec![
            make_chat("c-hib", "ws-1", ChatPhase::Idle, true, true),
            make_chat("c-open", "ws-1", ChatPhase::Ready, false, true),
        ];

        let terminals = vec![make_terminal(
            "t-hib",
            "ws-1",
            TerminalPlacement::WorkspaceTab,
            false,
            TerminalRuntimeState::Hibernated,
            true,
        )];

        assert_eq!(
            plan_lifecycle(
                LifecycleRequest::ResumeChat {
                    chat_id: ChatId::from("c-hib"),
                },
                &chats,
                &terminals,
                &[],
                true,
            ),
            LifecyclePlan::Execute(LifecycleEffect::ResumeChat {
                chat_id: ChatId::from("c-hib"),
            })
        );
        assert_eq!(
            plan_lifecycle(
                LifecycleRequest::ResumeChat {
                    chat_id: ChatId::from("c-open"),
                },
                &chats,
                &terminals,
                &[],
                true,
            ),
            LifecyclePlan::NoOp
        );
        assert_eq!(
            plan_lifecycle(
                LifecycleRequest::ResumeTerminal {
                    terminal_id: TerminalId::from("t-hib"),
                },
                &chats,
                &terminals,
                &[],
                true,
            ),
            LifecyclePlan::Execute(LifecycleEffect::ResumeTerminal {
                terminal_id: TerminalId::from("t-hib"),
            })
        );
        assert_eq!(
            plan_lifecycle(
                LifecycleRequest::ResetChat {
                    chat_id: ChatId::from("c-open"),
                },
                &chats,
                &terminals,
                &[],
                true,
            ),
            LifecyclePlan::Execute(LifecycleEffect::ResetChat {
                chat_id: ChatId::from("c-open"),
            })
        );

        let rewind = plan_lifecycle(
            LifecycleRequest::RewindTurn {
                chat_id: ChatId::from("c-open"),
                turn: 3,
                preview: Some("hello".to_string()),
                capabilities: RewindCapabilities {
                    conversation: true,
                    files: true,
                },
            },
            &chats,
            &terminals,
            &[],
            true,
        );

        assert!(matches!(
            rewind,
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::RewindTurn { turn: 3, .. },
                tone: ConfirmToneSpec::Danger,
                effect: LifecycleEffect::RewindTurn {
                    turn: 3,
                    scope: RewindScope::ConversationAndFiles,
                    ..
                },
                ..
            })
        ));

        let cache_send = plan_lifecycle(
            LifecycleRequest::CacheExpiredSend {
                chat_id: ChatId::from("c-open"),
                text: "retry".to_string(),
                attachments: Vec::new(),
                references: Vec::new(),
                steer: false,
                elapsed_ms: 90_000,
                ttl_minutes: 5,
            },
            &chats,
            &terminals,
            &[],
            true,
        );

        assert!(matches!(
            cache_send,
            LifecyclePlan::Confirm(ConfirmSpec {
                kind: ConfirmKind::CacheExpiredSend {
                    elapsed_ms: 90_000,
                    ttl_minutes: 5,
                },
                tone: ConfirmToneSpec::Warning,
                effect: LifecycleEffect::SubmitCacheExpiredPrompt { .. },
                ..
            })
        ));
    }
}
