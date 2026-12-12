//! Shared conversation lifecycle badge helpers used by resume, history, and session panels.

use gpui::{App, SharedString};
use nmd_i18n::tr;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_ui::{Badge, UiTone};

/// Returns the localized status label for a conversation's lifecycle (or `"Current"` when active).
pub fn chat_lifecycle_badge_label(
    lifecycle: ChatLifecycle,
    is_active: bool,
    cx: &App,
) -> SharedString {
    if is_active {
        tr!(cx, "resume.status_current")
    } else {
        match lifecycle {
            ChatLifecycle::Open => tr!(cx, "resume.status_open"),
            ChatLifecycle::Closed => tr!(cx, "resume.status_closed"),
            ChatLifecycle::Archived => tr!(cx, "resume.status_archived"),
        }
    }
}

/// Returns the semantic [`UiTone`] for a conversation's lifecycle (or `Accent` when active).
pub const fn chat_lifecycle_badge_tone(lifecycle: ChatLifecycle, is_active: bool) -> UiTone {
    if is_active {
        UiTone::Accent
    } else {
        match lifecycle {
            ChatLifecycle::Open => UiTone::Ok,
            ChatLifecycle::Closed => UiTone::Neutral,
            ChatLifecycle::Archived => UiTone::Warn,
        }
    }
}

/// Builds a styled [`Badge`] for a conversation's lifecycle state.
pub fn chat_lifecycle_badge(lifecycle: ChatLifecycle, is_active: bool, cx: &App) -> Badge {
    Badge::new(chat_lifecycle_badge_label(lifecycle, is_active, cx))
        .tone(chat_lifecycle_badge_tone(lifecycle, is_active))
}

/// Sort rank prioritizing resumable closed sessions ahead of open, active, and archived sessions.
pub const fn chat_lifecycle_sort_rank(lifecycle: ChatLifecycle, is_active: bool) -> u8 {
    match lifecycle {
        ChatLifecycle::Closed => 0,
        ChatLifecycle::Open if !is_active => 1,
        ChatLifecycle::Open => 2,
        ChatLifecycle::Archived => 3,
    }
}
