//! Headless terminal formatting helpers: CWD normalization, Agent Markdown context export,
//! display title resolution, and profile lookup.

use std::path::Path;

use nmd_protocol::path::normalize_osc7_cwd;
use nmd_protocol::terminal::TerminalProfile;
use nmd_protocol::utils::safe_markdown_fence;

const MAX_ASK_AGENT_CHARS: usize = 12_000;
const ASK_AGENT_HEAD_CHARS: usize = 3_000;
const ASK_AGENT_TAIL_CHARS: usize = 8_800;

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

    if let Some(dir) = cwd.map(normalize_osc7_cwd).filter(|d| !d.is_empty()) {
        header_parts.push(format!("Directory: `{dir}`"));
    }

    if let Some(code) = exit_code {
        header_parts.push(format!("Exit code: `{code}`"));
    }

    let trimmed = output.trim_end_matches(['\r', '\n']);
    let body = truncate_terminal_output(trimmed);

    let fence = safe_markdown_fence(&body);

    let mut out = String::new();

    if !header_parts.is_empty() {
        out.push_str(&header_parts.join(" · "));
        out.push('\n');
    }

    out.push_str(&fence);
    out.push('\n');
    out.push_str(&body);

    if !body.is_empty() {
        out.push('\n');
    }

    out.push_str(&fence);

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
/// `custom_title -> OSC title -> profile name -> shell basename -> fallback`.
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
        let file_name = shell_trimmed
            .rsplit(['/', '\\'])
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(shell_trimmed);

        let base = Path::new(file_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(file_name);

        return base.to_string();
    }

    fallback.to_string()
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
        assert!(with_ticks.contains("````\nbefore ```code``` after\n````"));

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
            resolve_terminal_display_title(None, "", None, "C:\\tools\\pwsh.exe", "Terminal"),
            "pwsh"
        );
        assert_eq!(
            resolve_terminal_display_title(None, "", None, "", "Terminal"),
            "Terminal"
        );
    }
}
