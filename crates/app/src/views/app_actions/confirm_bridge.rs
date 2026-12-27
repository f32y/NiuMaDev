//! Bridges `nmd_app_core::ConfirmSpec` values into `ShellOverlayState` and localized dialog copy.

use gpui::{App, Entity, SharedString};
use nmd_app_core::{ConfirmKind, ConfirmSpec, ConfirmToneSpec, LifecycleEffect, TabCloseEffect};
use nmd_i18n::tr;
use nmd_ui::ConfirmTone;

use crate::views::ShellOverlayState;
use crate::views::cache_expiry::{format_cache_minutes_label, format_elapsed_cache_duration};

pub(crate) struct ConfirmDialogCopy {
    pub(crate) id: &'static str,
    pub(crate) title: SharedString,
    pub(crate) message: SharedString,
    pub(crate) confirm_label: SharedString,
    pub(crate) detail: Option<SharedString>,
}

pub(crate) fn map_confirm_tone(tone: ConfirmToneSpec) -> ConfirmTone {
    match tone {
        ConfirmToneSpec::Neutral => ConfirmTone::Neutral,
        ConfirmToneSpec::Warning => ConfirmTone::Warning,
        ConfirmToneSpec::Danger => ConfirmTone::Danger,
    }
}

pub(crate) fn confirm_kind_copy(kind: &ConfirmKind, cx: &App) -> ConfirmDialogCopy {
    match kind {
        ConfirmKind::CloseChat {
            title,
            is_busy,
            has_busy_drawer,
        } => ConfirmDialogCopy {
            id: "confirm-close-chat",
            title: tr!(cx, "confirm.close_chat_title"),
            message: if *has_busy_drawer {
                tr!(cx, "confirm.close_chat_busy_drawer_message", title = title)
            } else if *is_busy {
                tr!(cx, "confirm.close_chat_busy_message", title = title)
            } else {
                tr!(cx, "confirm.close_chat_message", title = title)
            },
            confirm_label: tr!(cx, "confirm.close_tab_confirm"),
            detail: None,
        },
        ConfirmKind::CloseTerminal { title, is_busy } => ConfirmDialogCopy {
            id: "confirm-close-terminal",
            title: tr!(cx, "confirm.close_terminal_title"),
            message: if *is_busy {
                tr!(cx, "confirm.close_terminal_busy_message", title = title)
            } else {
                tr!(cx, "confirm.close_terminal_message", title = title)
            },
            confirm_label: tr!(cx, "confirm.close_tab_confirm"),
            detail: None,
        },
        ConfirmKind::CloseChatDrawer { title, is_busy } => ConfirmDialogCopy {
            id: "confirm-close-drawer",
            title: tr!(cx, "confirm.close_drawer_title"),
            message: if *is_busy {
                tr!(cx, "confirm.close_drawer_busy_message", title = title)
            } else {
                tr!(cx, "confirm.close_drawer_message", title = title)
            },
            confirm_label: tr!(cx, "confirm.close_drawer_confirm"),
            detail: None,
        },
        ConfirmKind::CloseWorkspaceTabs {
            name,
            tab_count,
            busy_count,
            ..
        } => ConfirmDialogCopy {
            id: "confirm-close-workspace-tabs",
            title: tr!(cx, "confirm.close_all_title", name = name),
            message: if *busy_count > 0 {
                tr!(
                    cx,
                    "confirm.close_all_busy_message",
                    count = *tab_count,
                    busy = *busy_count
                )
            } else {
                tr!(cx, "confirm.close_all_message", count = *tab_count)
            },
            confirm_label: tr!(cx, "confirm.close_all_confirm"),
            detail: None,
        },
        ConfirmKind::CloseOtherTabs {
            name,
            tab_count,
            busy_count,
            ..
        } => ConfirmDialogCopy {
            id: "confirm-close-other-tabs",
            title: tr!(cx, "confirm.close_others_title", name = name),
            message: if *busy_count > 0 {
                tr!(
                    cx,
                    "confirm.close_others_busy_message",
                    count = *tab_count,
                    busy = *busy_count
                )
            } else {
                tr!(cx, "confirm.close_others_message", count = *tab_count)
            },
            confirm_label: tr!(cx, "confirm.close_others_confirm"),
            detail: None,
        },
        ConfirmKind::CloseWindow {
            busy_count,
            quit_app,
            ..
        } => {
            let (title, message, confirm_label) = match (*quit_app, *busy_count > 0) {
                (true, true) => (
                    tr!(cx, "confirm.quit_app_title"),
                    tr!(cx, "confirm.quit_app_busy_message", count = *busy_count),
                    tr!(cx, "confirm.quit_app_confirm"),
                ),
                (true, false) => (
                    tr!(cx, "confirm.quit_app_title"),
                    tr!(cx, "confirm.quit_app_message"),
                    tr!(cx, "confirm.quit_app_confirm"),
                ),
                (false, true) => (
                    tr!(cx, "confirm.close_window_title"),
                    tr!(cx, "confirm.close_window_busy_message", count = *busy_count),
                    tr!(cx, "confirm.close_window_confirm"),
                ),
                (false, false) => (
                    tr!(cx, "confirm.close_window_title"),
                    tr!(cx, "confirm.close_window_message"),
                    tr!(cx, "confirm.close_window_confirm"),
                ),
            };

            ConfirmDialogCopy {
                id: "confirm-close-window",
                title,
                message,
                confirm_label,
                detail: None,
            }
        }
        ConfirmKind::HibernateChat {
            title,
            has_busy_drawer,
        } => ConfirmDialogCopy {
            id: "confirm-hibernate-chat",
            title: tr!(cx, "confirm.hibernate_chat_title"),
            message: if *has_busy_drawer {
                tr!(
                    cx,
                    "confirm.hibernate_chat_busy_drawer_message",
                    title = title
                )
            } else {
                tr!(cx, "confirm.hibernate_chat_message", title = title)
            },
            confirm_label: tr!(cx, "confirm.hibernate_confirm"),
            detail: None,
        },
        ConfirmKind::HibernateTerminal { title } => ConfirmDialogCopy {
            id: "confirm-hibernate-terminal",
            title: tr!(cx, "confirm.hibernate_terminal_title"),
            message: tr!(cx, "confirm.hibernate_terminal_message", title = title),
            confirm_label: tr!(cx, "confirm.hibernate_confirm"),
            detail: None,
        },
        ConfirmKind::HibernateWorkspaceChats {
            name, busy_count, ..
        } => ConfirmDialogCopy {
            id: "confirm-hibernate-workspace-chats",
            title: tr!(cx, "confirm.hibernate_all_title", name = name),
            message: tr!(
                cx,
                "confirm.hibernate_all_busy_message",
                count = *busy_count
            ),
            confirm_label: tr!(cx, "confirm.hibernate_confirm"),
            detail: None,
        },
        ConfirmKind::ArchiveChat {
            title,
            has_busy_drawer,
        } => ConfirmDialogCopy {
            id: "confirm-archive-chat",
            title: tr!(cx, "confirm.archive_chat_title"),
            message: if *has_busy_drawer {
                tr!(
                    cx,
                    "confirm.archive_chat_busy_drawer_message",
                    title = title
                )
            } else {
                tr!(cx, "confirm.archive_chat_message", title = title)
            },
            confirm_label: tr!(cx, "confirm.archive_confirm"),
            detail: None,
        },
        ConfirmKind::DeleteChat {
            title,
            is_busy,
            has_busy_drawer,
        } => ConfirmDialogCopy {
            id: "confirm-delete-chat",
            title: tr!(cx, "confirm.delete_chat_title"),
            message: tr!(cx, "confirm.delete_chat_message", title = title),
            confirm_label: tr!(cx, "common.delete"),
            detail: if *has_busy_drawer {
                Some(tr!(cx, "confirm.close_drawer_busy_message", title = title))
            } else if *is_busy {
                Some(tr!(cx, "confirm.hibernate_chat_message", title = title))
            } else {
                None
            },
        },
        ConfirmKind::DeleteWorkspace { name } => ConfirmDialogCopy {
            id: "confirm-delete-workspace",
            title: tr!(cx, "confirm.delete_workspace_title", name = name),
            message: tr!(cx, "confirm.delete_workspace_message"),
            confirm_label: tr!(cx, "confirm.delete_workspace_with_data"),
            detail: None,
        },
        ConfirmKind::DeleteBot { name } => ConfirmDialogCopy {
            id: "confirm-delete-bot",
            title: tr!(cx, "bot.delete_title"),
            message: tr!(cx, "bot.delete_message", name = name),
            confirm_label: tr!(cx, "bot.delete_confirm"),
            detail: None,
        },
        ConfirmKind::DeleteSideChat { title, is_busy } => ConfirmDialogCopy {
            id: "confirm-delete-side-chat",
            title: tr!(cx, "confirm.delete_side_chat_title"),
            message: if *is_busy {
                tr!(cx, "confirm.delete_side_chat_busy_message", title = title)
            } else {
                tr!(cx, "confirm.delete_side_chat_message", title = title)
            },
            confirm_label: tr!(cx, "common.delete"),
            detail: None,
        },
        ConfirmKind::ForkTurn {
            turn,
            preview,
            is_latest_turn,
        } => ConfirmDialogCopy {
            id: "confirm-fork-turn",
            title: tr!(cx, "confirm.fork_turn_title", turn = *turn),
            message: if *is_latest_turn {
                tr!(cx, "confirm.fork_turn_latest_message", turn = *turn)
            } else {
                tr!(cx, "confirm.fork_turn_truncated_message", turn = *turn)
            },
            confirm_label: tr!(cx, "confirm.fork_confirm"),
            detail: preview.as_ref().map(|p| SharedString::from(p.clone())),
        },
        ConfirmKind::RewindTurn { turn, preview, .. } => ConfirmDialogCopy {
            id: "confirm-rewind-turn",
            title: tr!(cx, "confirm.rewind_turn_title", turn = *turn),
            message: tr!(
                cx,
                "confirm.rewind_turn_conversation_only_message",
                turn = *turn
            ),
            confirm_label: tr!(cx, "confirm.rewind_confirm"),
            detail: preview.as_ref().map(|p| SharedString::from(p.clone())),
        },
        ConfirmKind::CacheExpiredSend {
            elapsed_ms,
            ttl_minutes,
        } => {
            let elapsed = format_elapsed_cache_duration(*elapsed_ms, cx);
            let ttl = format_cache_minutes_label(*ttl_minutes, cx);

            ConfirmDialogCopy {
                id: "confirm-cache-expired-send",
                title: tr!(cx, "composer.cache_expired_confirm_title"),
                message: tr!(cx, "composer.cache_expired_confirm_message"),
                confirm_label: tr!(cx, "composer.cache_expired_confirm_send"),
                detail: Some(tr!(
                    cx,
                    "composer.cache_expired_confirm_detail",
                    elapsed = elapsed,
                    ttl = ttl
                )),
            }
        }
    }
}

pub(crate) fn open_tab_close_confirm(
    overlays: &Entity<ShellOverlayState>,
    spec: ConfirmSpec<TabCloseEffect>,
    cx: &mut App,
) {
    overlays.update(cx, |o, cx| o.confirm_tab_close_spec(spec, cx));
}

pub(crate) fn open_lifecycle_confirm(
    overlays: &Entity<ShellOverlayState>,
    spec: ConfirmSpec<LifecycleEffect>,
    cx: &mut App,
) {
    overlays.update(cx, |o, cx| o.confirm_lifecycle_spec(spec, cx));
}
