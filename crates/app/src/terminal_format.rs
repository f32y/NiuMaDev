//! Terminal-to-Agent Markdown formatting, profile icon resolution, and display title helpers.

use std::path::Path;

use nmt_protocol::terminal::{TerminalProfile, TerminalProfileIcon};
use nmt_ui::IconName;

const MAX_ASK_AGENT_CHARS: usize = 12_000;
const ASK_AGENT_HEAD_CHARS: usize = 3_000;
const ASK_AGENT_TAIL_CHARS: usize = 8_800;

/// Normalizes `file://` URLs and leading Windows `/C:/...` slash prefixes in CWDs.
pub fn normalize_terminal_cwd(raw: &str) -> String {
    let trimmed = raw.trim();

    let stripped = if let Some(rest) = trimmed.strip_prefix("file://") {
        // Strip optional `localhost` or hostname before `/...`.
        if let Some(local) = rest.strip_prefix("localhost/") {
            format!("/{local}")
        } else if rest.starts_with('/') {
            rest.to_string()
        } else if let Some(slash) = rest.find('/') {
            rest[slash..].to_string()
        } else {
            rest.to_string()
        }
    } else {
        trimmed.to_string()
    };

    let bytes = stripped.as_bytes();

    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        stripped[1..].to_string()
    } else {
        stripped
    }
}

/// Formats terminal command metadata and output into a Markdown block ready to append
/// to an Agent conversation composer draft:
/// - normalizes `file://` and Windows `/C:/` working directories,
/// - upgrades code fences to `~~~~` if output contains ```` ``` ````,
/// - truncates outputs exceeding 12,000 characters to head (3,000) + ellipsis + tail (8,800).
pub fn format_terminal_context_for_agent(
    command: Option<&str>,
    cwd: Option<&str>,
    exit_code: Option<i32>,
    output: &str,
) -> String {
    let mut header_parts: Vec<String> = Vec::new();

    if let Some(cmd) = command.map(str::trim).filter(|c| !c.is_empty()) {
        header_parts.push(format!("Command: `{cmd}`"));
    }

    if let Some(dir) = cwd.map(normalize_terminal_cwd).filter(|d| !d.is_empty()) {
        header_parts.push(format!("Directory: `{dir}`"));
    }

    if let Some(code) = exit_code {
        header_parts.push(format!("Exit code: `{code}`"));
    }

    let trimmed = output.trim_end_matches(['\r', '\n']);
    let body = truncate_terminal_output(trimmed);

    let fence = if body.contains("```") { "~~~~" } else { "```" };

    let mut out = String::new();

    if !header_parts.is_empty() {
        out.push_str(&header_parts.join(" · "));
        out.push('\n');
    }

    out.push_str(fence);
    out.push('\n');
    out.push_str(&body);

    if !body.is_empty() {
        out.push('\n');
    }

    out.push_str(fence);

    out
}

fn truncate_terminal_output(text: &str) -> String {
    let total_chars = text.chars().count();

    if total_chars <= MAX_ASK_AGENT_CHARS {
        return text.to_string();
    }

    let omitted = total_chars.saturating_sub(ASK_AGENT_HEAD_CHARS + ASK_AGENT_TAIL_CHARS);
    let head: String = text.chars().take(ASK_AGENT_HEAD_CHARS).collect();

    let tail: String = text
        .chars()
        .skip(total_chars.saturating_sub(ASK_AGENT_TAIL_CHARS))
        .collect();

    format!("{head}\n... ({omitted} characters omitted) ...\n{tail}")
}

/// Resolves display title priority:
/// `custom_title -> OSC title -> profile name -> shell basename -> "Terminal"`.
pub fn resolve_terminal_display_title(
    custom_title: Option<&str>,
    osc_title: &str,
    profile_name: Option<&str>,
    shell: &str,
    fallback: &str,
) -> String {
    if let Some(custom) = custom_title.map(str::trim).filter(|s| !s.is_empty()) {
        return custom.to_string();
    }

    let osc = osc_title.trim();

    if !osc.is_empty() {
        return osc.to_string();
    }

    if let Some(profile) = profile_name.map(str::trim).filter(|s| !s.is_empty()) {
        return profile.to_string();
    }

    let shell_trimmed = shell.trim();

    if !shell_trimmed.is_empty() {
        let base = Path::new(shell_trimmed)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(shell_trimmed);

        return base.to_string();
    }

    fallback.to_string()
}

/// Maps a persisted `TerminalProfileIcon` onto a bundled Lucide `IconName`.
pub fn terminal_profile_icon(icon: Option<TerminalProfileIcon>) -> IconName {
    match icon.unwrap_or(TerminalProfileIcon::Terminal) {
        TerminalProfileIcon::Terminal => IconName::Terminal,
        TerminalProfileIcon::Powershell => IconName::ChevronRight,
        TerminalProfileIcon::Cmd => IconName::Monitor,
        TerminalProfileIcon::Bash => IconName::FileCode,
        TerminalProfileIcon::Zsh => IconName::Sparkles,
        TerminalProfileIcon::Fish => IconName::Layers,
        TerminalProfileIcon::Wsl => IconName::Cpu,
        TerminalProfileIcon::Ssh => IconName::Globe,
        TerminalProfileIcon::Custom => IconName::Wrench,
    }
}

/// Finds a profile by ID in the merged catalog.
pub fn find_terminal_profile<'a>(
    profiles: &'a [TerminalProfile],
    id: Option<&str>,
) -> Option<&'a TerminalProfile> {
    let target = id?;

    profiles
        .iter()
        .find(|profile| profile.id.as_str() == target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_file_urls_and_windows_drive_slash_paths() {
        assert_eq!(
            normalize_terminal_cwd("file:///C:/Users/dev/project"),
            "C:/Users/dev/project"
        );
        assert_eq!(
            normalize_terminal_cwd("file://localhost/Users/dev/repo"),
            "/Users/dev/repo"
        );
        assert_eq!(normalize_terminal_cwd("/D:/work"), "D:/work");
    }

    #[test]
    fn ask_agent_upgrades_fence_and_truncates_long_output() {
        let with_ticks = format_terminal_context_for_agent(
            Some("cargo test"),
            Some("file:///C:/repo"),
            Some(1),
            "before ```code``` after",
        );

        assert!(with_ticks.contains("Command: `cargo test`"));
        assert!(with_ticks.contains("Directory: `C:/repo`"));
        assert!(with_ticks.contains("Exit code: `1`"));
        assert!(with_ticks.contains("~~~~\nbefore ```code``` after\n~~~~"));

        let huge = "x".repeat(15_000);
        let formatted = format_terminal_context_for_agent(None, None, None, &huge);

        assert!(formatted.contains("3200 characters omitted"));
    }

    #[test]
    fn display_title_follows_strict_priority_order() {
        assert_eq!(
            resolve_terminal_display_title(
                Some("Custom"),
                "OSC",
                Some("PowerShell"),
                "pwsh.exe",
                "Terminal"
            ),
            "Custom"
        );
        assert_eq!(
            resolve_terminal_display_title(None, "OSC", Some("PowerShell"), "pwsh.exe", "Terminal"),
            "OSC"
        );
        assert_eq!(
            resolve_terminal_display_title(None, "", Some("PowerShell"), "pwsh.exe", "Terminal"),
            "PowerShell"
        );
        assert_eq!(
            resolve_terminal_display_title(None, "", None, "C:\\bin\\pwsh.exe", "Terminal"),
            "pwsh"
        );
        assert_eq!(
            resolve_terminal_display_title(None, "", None, "", "Terminal"),
            "Terminal"
        );
    }
}
