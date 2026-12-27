//! Pure tab-close, busy-tab aggregation, and empty-chat disposition planning.

use nmd_base::id::{ChatId, TerminalId, WorkspaceId};

use crate::actions::{ConfirmKind, ConfirmSpec, ConfirmToneSpec};
use crate::shell_models::{
    ChatSummary, TerminalSummary, WorkspaceTabRef, count_closable_workspace_tabs, is_chat_busy,
};

/// Deduplicated busy-tab counts across chats, bound drawers, and standalone terminals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TabBusySummary {
    pub busy_tab_count: usize,
    pub busy_chat_count: usize,
    pub busy_terminal_count: usize,
    pub has_busy_terminal: bool,
}

/// User confirmation preferences governing tab and window close prompts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TabClosePrefs {
    pub confirm_before_close_tab: bool,
    pub confirm_before_close_window: bool,
}

/// Target scope for a tab, drawer, or window close request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabCloseScope {
    Single {
        tab: WorkspaceTabRef,
        title: String,
    },
    Others {
        keep: WorkspaceTabRef,
        workspace_id: WorkspaceId,
        workspace_name: String,
    },
    WorkspaceAll {
        workspace_id: WorkspaceId,
        workspace_name: String,
    },
    ChatDrawer {
        chat_id: ChatId,
        terminal_id: TerminalId,
        title: String,
    },
    Window {
        quit_app: bool,
    },
}

/// Concrete close effect executed immediately or upon confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabCloseEffect {
    CloseChat(ChatId),
    CloseTerminal(TerminalId),
    CloseChatDrawer {
        chat_id: ChatId,
        terminal_id: TerminalId,
    },
    CloseWorkspaceTabs {
        workspace_id: WorkspaceId,
        keep: Option<WorkspaceTabRef>,
    },
    CloseWindow {
        quit_app: bool,
    },
}

/// Planned outcome for a tab or window close request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabClosePlan {
    NoOp,
    Confirm(ConfirmSpec<TabCloseEffect>),
    Execute(TabCloseEffect),
}

/// Disposition rule for an untouched empty chat tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyChatDisposition {
    Keep,
    ReplaceInPlace,
    Discard,
}

/// Inputs describing whether an empty chat tab holds user state that prevents silent removal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EmptyChatDispositionInput {
    pub has_content: bool,
    pub has_custom_title: bool,
    pub pinned: bool,
    pub is_working: bool,
    pub has_live_items: bool,
    pub has_draft: bool,
    pub has_side_chats: bool,
}

/// Returns true when any terminal drawer bound to `chat_id` is busy or spawning.
pub fn bound_drawer_is_busy_or_spawning(chat_id: &ChatId, terminals: &[TerminalSummary]) -> bool {
    terminals
        .iter()
        .any(|term| term.drawer_chat_id() == Some(chat_id) && term.is_busy_or_spawning())
}

/// Counts closable workspace tabs excluding pinned chats and an optional kept tab.
pub fn count_closable_other_workspace_tabs(
    workspace_id: &WorkspaceId,
    keep: Option<&WorkspaceTabRef>,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
) -> usize {
    let Some(keep) = keep else {
        return count_closable_workspace_tabs(workspace_id, chats, terminals);
    };

    let unpinned_chats = chats
        .iter()
        .filter(|chat| {
            &chat.workspace_id == workspace_id
                && !chat.pinned
                && !matches!(keep, WorkspaceTabRef::Chat(id) if id == &chat.chat_id)
        })
        .count();

    let standalone_terms = terminals
        .iter()
        .filter(|term| {
            &term.workspace_id == workspace_id
                && term.is_workspace_tab()
                && !matches!(keep, WorkspaceTabRef::Terminal(id) if id == &term.id)
        })
        .count();

    unpinned_chats + standalone_terms
}

/// Aggregates busy tabs across chats, bound chat drawers, and standalone terminals.
///
/// A busy chat whose bound terminal drawer is also busy counts as 1 busy tab (never 2).
/// When `exclude_pinned` is true, drawers bound to pinned chats are excluded alongside their chat.
pub fn summarize_busy_tabs(
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
    workspace_filter: Option<&WorkspaceId>,
    exclude_pinned: bool,
    exclude_hibernated: bool,
) -> TabBusySummary {
    summarize_busy_tabs_excluding(
        chats,
        terminals,
        workspace_filter,
        exclude_pinned,
        exclude_hibernated,
        None,
    )
}

/// Aggregates busy tabs like [`summarize_busy_tabs`], optionally skipping one kept tab.
pub fn summarize_busy_tabs_excluding(
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
    workspace_filter: Option<&WorkspaceId>,
    exclude_pinned: bool,
    exclude_hibernated: bool,
    keep: Option<&WorkspaceTabRef>,
) -> TabBusySummary {
    let mut summary = TabBusySummary::default();

    for chat in chats {
        if workspace_filter.is_some_and(|ws| &chat.workspace_id != ws) {
            continue;
        }
        if exclude_pinned && chat.pinned {
            continue;
        }
        if exclude_hibernated && chat.hibernated {
            continue;
        }
        if matches!(keep, Some(WorkspaceTabRef::Chat(id)) if id == &chat.chat_id) {
            continue;
        }

        let chat_busy = is_chat_busy(chat);
        let drawer_busy = bound_drawer_is_busy_or_spawning(&chat.chat_id, terminals);

        if chat_busy || drawer_busy {
            summary.busy_tab_count += 1;
        }
        if chat_busy {
            summary.busy_chat_count += 1;
        }
        if drawer_busy {
            summary.busy_terminal_count += 1;
            summary.has_busy_terminal = true;
        }
    }

    for term in terminals {
        if workspace_filter.is_some_and(|ws| &term.workspace_id != ws) {
            continue;
        }
        if exclude_hibernated && term.hibernated {
            continue;
        }
        if !term.is_busy_or_spawning() {
            continue;
        }

        if term.is_workspace_tab() {
            if matches!(keep, Some(WorkspaceTabRef::Terminal(id)) if id == &term.id) {
                continue;
            }
            summary.busy_tab_count += 1;
            summary.busy_terminal_count += 1;
            summary.has_busy_terminal = true;
        } else if let Some(parent_chat_id) = term.drawer_chat_id() {
            let has_parent_chat = chats.iter().any(|chat| &chat.chat_id == parent_chat_id);

            if !has_parent_chat
                && !matches!(keep, Some(WorkspaceTabRef::Chat(id)) if id == parent_chat_id)
            {
                summary.busy_tab_count += 1;
                summary.busy_terminal_count += 1;
                summary.has_busy_terminal = true;
            }
        }
    }

    summary
}

pub(super) fn close_confirm_tone(has_busy_terminal: bool, has_any_busy: bool) -> ConfirmToneSpec {
    if has_busy_terminal {
        ConfirmToneSpec::Danger
    } else if has_any_busy {
        ConfirmToneSpec::Warning
    } else {
        ConfirmToneSpec::Neutral
    }
}

fn confirm_or_execute(
    should_confirm: bool,
    kind: ConfirmKind,
    has_busy_terminal: bool,
    is_busy: bool,
    effect: TabCloseEffect,
) -> TabClosePlan {
    if should_confirm {
        TabClosePlan::Confirm(ConfirmSpec {
            kind,
            tone: close_confirm_tone(has_busy_terminal, is_busy),
            allow_dont_ask_again: !is_busy,
            effect,
        })
    } else {
        TabClosePlan::Execute(effect)
    }
}

/// Computes whether a close request should no-op, prompt for confirmation, or execute directly.
pub fn plan_tab_close(
    scope: TabCloseScope,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
    prefs: TabClosePrefs,
) -> TabClosePlan {
    match scope {
        TabCloseScope::Single {
            tab: WorkspaceTabRef::Chat(chat_id),
            title,
        } => {
            let Some(chat) = chats.iter().find(|entry| entry.chat_id == chat_id) else {
                return TabClosePlan::NoOp;
            };

            let has_busy_drawer = bound_drawer_is_busy_or_spawning(&chat_id, terminals);
            let is_busy = is_chat_busy(chat) || has_busy_drawer;

            confirm_or_execute(
                is_busy || prefs.confirm_before_close_tab,
                ConfirmKind::CloseChat {
                    title,
                    is_busy,
                    has_busy_drawer,
                },
                has_busy_drawer,
                is_busy,
                TabCloseEffect::CloseChat(chat_id),
            )
        }
        TabCloseScope::Single {
            tab: WorkspaceTabRef::Terminal(terminal_id),
            title,
        } => {
            let Some(term) = terminals.iter().find(|entry| entry.id == terminal_id) else {
                return TabClosePlan::NoOp;
            };

            let is_busy = term.is_busy_or_spawning();

            confirm_or_execute(
                is_busy || prefs.confirm_before_close_tab,
                ConfirmKind::CloseTerminal { title, is_busy },
                is_busy,
                is_busy,
                TabCloseEffect::CloseTerminal(terminal_id),
            )
        }
        TabCloseScope::ChatDrawer {
            chat_id,
            terminal_id,
            title,
        } => {
            let Some(term) = terminals.iter().find(|entry| entry.id == terminal_id) else {
                return TabClosePlan::NoOp;
            };

            let is_busy = term.is_busy_or_spawning();

            confirm_or_execute(
                is_busy || prefs.confirm_before_close_tab,
                ConfirmKind::CloseChatDrawer { title, is_busy },
                is_busy,
                is_busy,
                TabCloseEffect::CloseChatDrawer {
                    chat_id,
                    terminal_id,
                },
            )
        }
        TabCloseScope::WorkspaceAll {
            workspace_id,
            workspace_name,
        } => {
            plan_workspace_batch_close(workspace_id, workspace_name, None, chats, terminals, prefs)
        }
        TabCloseScope::Others {
            keep,
            workspace_id,
            workspace_name,
        } => plan_workspace_batch_close(
            workspace_id,
            workspace_name,
            Some(keep),
            chats,
            terminals,
            prefs,
        ),
        TabCloseScope::Window { quit_app } => {
            let summary = summarize_busy_tabs(chats, terminals, None, false, false);
            let is_busy = summary.busy_tab_count > 0;

            confirm_or_execute(
                is_busy || prefs.confirm_before_close_window,
                ConfirmKind::CloseWindow {
                    busy_count: summary.busy_tab_count,
                    has_busy_terminal: summary.has_busy_terminal,
                    quit_app,
                },
                summary.has_busy_terminal,
                is_busy,
                TabCloseEffect::CloseWindow { quit_app },
            )
        }
    }
}

fn plan_workspace_batch_close(
    workspace_id: WorkspaceId,
    workspace_name: String,
    keep: Option<WorkspaceTabRef>,
    chats: &[ChatSummary],
    terminals: &[TerminalSummary],
    prefs: TabClosePrefs,
) -> TabClosePlan {
    let tab_count =
        count_closable_other_workspace_tabs(&workspace_id, keep.as_ref(), chats, terminals);

    if tab_count == 0 {
        return TabClosePlan::NoOp;
    }

    let summary = summarize_busy_tabs_excluding(
        chats,
        terminals,
        Some(&workspace_id),
        true,
        false,
        keep.as_ref(),
    );
    let is_busy = summary.busy_tab_count > 0;

    let kind = if keep.is_some() {
        ConfirmKind::CloseOtherTabs {
            name: workspace_name,
            tab_count,
            busy_count: summary.busy_tab_count,
            has_busy_terminal: summary.has_busy_terminal,
        }
    } else {
        ConfirmKind::CloseWorkspaceTabs {
            name: workspace_name,
            tab_count,
            busy_count: summary.busy_tab_count,
            has_busy_terminal: summary.has_busy_terminal,
        }
    };

    confirm_or_execute(
        is_busy || prefs.confirm_before_close_tab,
        kind,
        summary.has_busy_terminal,
        is_busy,
        TabCloseEffect::CloseWorkspaceTabs { workspace_id, keep },
    )
}

/// Decides how an empty chat should be treated when closing or resuming another session.
pub fn resolve_empty_chat_disposition(
    input: EmptyChatDispositionInput,
    is_replacing_via_resume: bool,
) -> EmptyChatDisposition {
    if input.has_content
        || input.has_custom_title
        || input.pinned
        || input.is_working
        || input.has_live_items
        || input.has_draft
        || input.has_side_chats
    {
        return EmptyChatDisposition::Keep;
    }

    if is_replacing_via_resume {
        EmptyChatDisposition::ReplaceInPlace
    } else {
        EmptyChatDisposition::Discard
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::id::{ChatId, ProviderId, TerminalId, WorkspaceId};
    use nmd_protocol::chat::ChatPhase;
    use nmd_protocol::provider::ProviderType;
    use nmd_storage::records::TerminalPlacement;

    use super::*;
    use crate::shell_models::{ChatActivitySummary, TerminalRuntimeState};

    fn make_chat(
        id: &str,
        ws: &str,
        phase: ChatPhase,
        pinned: bool,
        hibernated: bool,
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
            pinned,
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

    #[test]
    fn summarize_deduplicates_busy_chat_and_bound_drawer_as_one_tab() {
        let ws = WorkspaceId::from("ws-1");
        let chats = vec![make_chat("c1", "ws-1", ChatPhase::Prompting, false, false)];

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

        let summary = summarize_busy_tabs(&chats, &terminals, Some(&ws), false, false);
        assert_eq!(summary.busy_tab_count, 1);
        assert_eq!(summary.busy_chat_count, 1);
        assert_eq!(summary.busy_terminal_count, 1);
        assert!(summary.has_busy_terminal);
    }

    #[test]
    fn summarize_excludes_drawer_bound_to_pinned_chat_when_exclude_pinned() {
        let ws = WorkspaceId::from("ws-1");
        let chats = vec![
            make_chat("c-pin", "ws-1", ChatPhase::Ready, true, false),
            make_chat("c-idle", "ws-1", ChatPhase::Ready, false, false),
        ];

        let terminals = vec![make_terminal(
            "d-pin",
            "ws-1",
            TerminalPlacement::ChatDrawer {
                chat_id: ChatId::from("c-pin"),
                open: true,
            },
            true,
            TerminalRuntimeState::Running,
            false,
        )];

        let closable = summarize_busy_tabs(&chats, &terminals, Some(&ws), true, false);
        assert_eq!(closable.busy_tab_count, 0);
        assert!(!closable.has_busy_terminal);

        let all = summarize_busy_tabs(&chats, &terminals, Some(&ws), false, false);
        assert_eq!(all.busy_tab_count, 1);
        assert!(all.has_busy_terminal);
    }

    #[test]
    fn single_chat_close_confirms_with_danger_when_bound_drawer_is_busy() {
        let chats = vec![make_chat("c1", "ws-1", ChatPhase::Ready, false, false)];

        let terminals = vec![make_terminal(
            "d1",
            "ws-1",
            TerminalPlacement::ChatDrawer {
                chat_id: ChatId::from("c1"),
                open: true,
            },
            false,
            TerminalRuntimeState::Spawning,
            false,
        )];

        let plan = plan_tab_close(
            TabCloseScope::Single {
                tab: WorkspaceTabRef::Chat(ChatId::from("c1")),
                title: "Chat 1".to_string(),
            },
            &chats,
            &terminals,
            TabClosePrefs::default(),
        );

        let TabClosePlan::Confirm(spec) = plan else {
            panic!("expected confirmation for busy drawer");
        };

        assert_eq!(spec.tone, ConfirmToneSpec::Danger);
        assert!(!spec.allow_dont_ask_again);
        assert!(matches!(
            spec.kind,
            ConfirmKind::CloseChat {
                is_busy: true,
                has_busy_drawer: true,
                ..
            }
        ));
    }

    #[test]
    fn direct_chat_drawer_close_checks_busy_and_confirm_pref() {
        let chats = vec![make_chat("c1", "ws-1", ChatPhase::Ready, false, false)];

        let idle_drawer = vec![make_terminal(
            "d1",
            "ws-1",
            TerminalPlacement::ChatDrawer {
                chat_id: ChatId::from("c1"),
                open: true,
            },
            false,
            TerminalRuntimeState::Running,
            false,
        )];

        let direct = plan_tab_close(
            TabCloseScope::ChatDrawer {
                chat_id: ChatId::from("c1"),
                terminal_id: TerminalId::from("d1"),
                title: "Drawer".to_string(),
            },
            &chats,
            &idle_drawer,
            TabClosePrefs::default(),
        );
        assert!(matches!(direct, TabClosePlan::Execute(_)));

        let pref_confirm = plan_tab_close(
            TabCloseScope::ChatDrawer {
                chat_id: ChatId::from("c1"),
                terminal_id: TerminalId::from("d1"),
                title: "Drawer".to_string(),
            },
            &chats,
            &idle_drawer,
            TabClosePrefs {
                confirm_before_close_tab: true,
                confirm_before_close_window: false,
            },
        );

        let TabClosePlan::Confirm(pref_spec) = pref_confirm else {
            panic!("expected confirm when confirm_before_close_tab is enabled");
        };

        assert_eq!(pref_spec.tone, ConfirmToneSpec::Neutral);
        assert!(pref_spec.allow_dont_ask_again);

        let busy_drawer = vec![make_terminal(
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

        let busy_confirm = plan_tab_close(
            TabCloseScope::ChatDrawer {
                chat_id: ChatId::from("c1"),
                terminal_id: TerminalId::from("d1"),
                title: "Drawer".to_string(),
            },
            &chats,
            &busy_drawer,
            TabClosePrefs::default(),
        );

        let TabClosePlan::Confirm(busy_spec) = busy_confirm else {
            panic!("expected confirm for busy drawer");
        };

        assert_eq!(busy_spec.tone, ConfirmToneSpec::Danger);
        assert!(!busy_spec.allow_dont_ask_again);
    }

    #[test]
    fn close_others_excludes_kept_tab_and_pinned_chats() {
        let ws = WorkspaceId::from("ws-1");

        let chats = vec![
            make_chat("c-keep", "ws-1", ChatPhase::Prompting, false, false),
            make_chat("c-pin", "ws-1", ChatPhase::Prompting, true, false),
            make_chat("c-other", "ws-1", ChatPhase::Ready, false, false),
        ];

        let terminals = vec![make_terminal(
            "t1",
            "ws-1",
            TerminalPlacement::WorkspaceTab,
            true,
            TerminalRuntimeState::Running,
            false,
        )];

        let plan = plan_tab_close(
            TabCloseScope::Others {
                keep: WorkspaceTabRef::Chat(ChatId::from("c-keep")),
                workspace_id: ws.clone(),
                workspace_name: "Repo".to_string(),
            },
            &chats,
            &terminals,
            TabClosePrefs::default(),
        );

        let TabClosePlan::Confirm(spec) = plan else {
            panic!("expected confirmation due to busy terminal t1");
        };

        assert_eq!(spec.tone, ConfirmToneSpec::Danger);
        assert_eq!(
            spec.kind,
            ConfirmKind::CloseOtherTabs {
                name: "Repo".to_string(),
                tab_count: 2,
                busy_count: 1,
                has_busy_terminal: true,
            }
        );
        assert_eq!(
            spec.effect,
            TabCloseEffect::CloseWorkspaceTabs {
                workspace_id: ws,
                keep: Some(WorkspaceTabRef::Chat(ChatId::from("c-keep"))),
            }
        );
    }

    #[test]
    fn close_window_uses_warning_for_busy_chat_and_danger_for_busy_terminal() {
        let chats = vec![make_chat("c1", "ws-1", ChatPhase::Prompting, false, false)];

        let plan_chat = plan_tab_close(
            TabCloseScope::Window { quit_app: true },
            &chats,
            &[],
            TabClosePrefs::default(),
        );

        let TabClosePlan::Confirm(spec_chat) = plan_chat else {
            panic!("expected confirm");
        };

        assert_eq!(spec_chat.tone, ConfirmToneSpec::Warning);
        assert!(!spec_chat.allow_dont_ask_again);

        let terms = vec![make_terminal(
            "t1",
            "ws-1",
            TerminalPlacement::WorkspaceTab,
            true,
            TerminalRuntimeState::Running,
            false,
        )];

        let plan_term = plan_tab_close(
            TabCloseScope::Window { quit_app: false },
            &[],
            &terms,
            TabClosePrefs::default(),
        );

        let TabClosePlan::Confirm(spec_term) = plan_term else {
            panic!("expected confirm");
        };

        assert_eq!(spec_term.tone, ConfirmToneSpec::Danger);
        assert!(!spec_term.allow_dont_ask_again);
    }

    #[test]
    fn empty_chat_disposition_rules() {
        let empty = EmptyChatDispositionInput::default();
        assert_eq!(
            resolve_empty_chat_disposition(empty, false),
            EmptyChatDisposition::Discard
        );
        assert_eq!(
            resolve_empty_chat_disposition(empty, true),
            EmptyChatDisposition::ReplaceInPlace
        );

        let protected_cases = [
            EmptyChatDispositionInput {
                has_content: true,
                ..empty
            },
            EmptyChatDispositionInput {
                has_custom_title: true,
                ..empty
            },
            EmptyChatDispositionInput {
                pinned: true,
                ..empty
            },
            EmptyChatDispositionInput {
                is_working: true,
                ..empty
            },
            EmptyChatDispositionInput {
                has_live_items: true,
                ..empty
            },
            EmptyChatDispositionInput {
                has_draft: true,
                ..empty
            },
            EmptyChatDispositionInput {
                has_side_chats: true,
                ..empty
            },
        ];

        for case in protected_cases {
            assert_eq!(
                resolve_empty_chat_disposition(case, true),
                EmptyChatDisposition::Keep,
                "case={case:?} should be kept during resume"
            );
            assert_eq!(
                resolve_empty_chat_disposition(case, false),
                EmptyChatDisposition::Keep,
                "case={case:?} should be kept during discard"
            );
        }
    }
}
