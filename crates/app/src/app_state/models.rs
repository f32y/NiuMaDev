//! Shell summary data models re-exported from `nmd_app_core`, plus GPUI/terminal display helpers.

pub use nmd_app_core::shell_models::*;

use gpui::{App, SharedString};
use nmd_i18n::tr;
use nmd_protocol::terminal::TerminalProfile;
use nmd_terminal::{find_terminal_profile, resolve_terminal_display_title};

/// Resolves the localized display title for a terminal summary using merged terminal profiles.
pub fn terminal_display_title(
    term: &TerminalSummary,
    profiles: &[TerminalProfile],
    fallback: &str,
) -> String {
    let profile_name = find_terminal_profile(profiles, term.profile_id.as_deref())
        .map(|profile| profile.name.as_str());

    resolve_terminal_display_title(
        term.custom_title.as_deref(),
        &term.title,
        profile_name,
        &term.shell,
        fallback,
    )
}

/// Resolves a persisted conversation title for UI display, falling back to the localized
/// default title when legacy or untitled SQLite rows store an empty string.
pub fn display_chat_title(raw_title: &str, cx: &App) -> SharedString {
    let trimmed = raw_title.trim();

    if trimmed.is_empty() {
        tr!(cx, "chat.default_title")
    } else {
        SharedString::from(trimmed.to_string())
    }
}
