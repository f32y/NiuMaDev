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

/// Applies the `[Bot] ` title prefix used in Settings session management lists without duplicating
/// an existing `[Bot]` prefix.
pub(crate) fn format_settings_chat_title(title: SharedString, is_bot: bool) -> SharedString {
    if !is_bot || title.starts_with("[Bot]") {
        title
    } else {
        SharedString::from(format!("[Bot] {title}"))
    }
}

/// Resolves a persisted conversation title for Settings session management lists, applying the
/// localized fallback for empty titles and prepending `[Bot] ` when the conversation belongs to a Bot.
pub fn display_settings_chat_title(raw_title: &str, is_bot: bool, cx: &App) -> SharedString {
    format_settings_chat_title(display_chat_title(raw_title, cx), is_bot)
}

#[cfg(test)]
mod tests {
    use gpui::SharedString;

    use super::format_settings_chat_title;

    #[test]
    fn settings_chat_title_prefixes_bot_without_duplicating() {
        assert_eq!(
            format_settings_chat_title(SharedString::from("Daily Review"), false),
            "Daily Review"
        );
        assert_eq!(
            format_settings_chat_title(SharedString::from("Daily Review"), true),
            "[Bot] Daily Review"
        );
        assert_eq!(
            format_settings_chat_title(SharedString::from("[Bot] Daily Review"), true),
            "[Bot] Daily Review"
        );
    }
}
