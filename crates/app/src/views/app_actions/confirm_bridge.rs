//! Bridges `nmd_app_core::ConfirmSpec` values into `ShellOverlayState` and localized dialog copy.

use gpui::{App, Entity, SharedString};
use nmd_app_core::{ConfirmKind, ConfirmSpec, ConfirmToneSpec, LifecycleEffect, TabCloseEffect};
use nmd_i18n::tr;
use nmd_ui::ConfirmTone;

use super::super::ShellOverlayState;

pub(crate) struct ConfirmDialogCopy {
    pub(crate) id: &'static str,
    pub(crate) title: SharedString,
    pub(crate) message: SharedString,
    pub(crate) confirm_label: SharedString,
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
        },
        ConfirmKind::HibernateTerminal { title } => ConfirmDialogCopy {
            id: "confirm-hibernate-terminal",
            title: tr!(cx, "confirm.hibernate_terminal_title"),
            message: tr!(cx, "confirm.hibernate_terminal_message", title = title),
            confirm_label: tr!(cx, "confirm.hibernate_confirm"),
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
        },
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
