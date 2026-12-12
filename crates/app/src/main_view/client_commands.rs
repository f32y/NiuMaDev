//! Client-side built-in slash command definitions, merging, and draft parsing.

use std::collections::HashSet;

use gpui::App;
use nmd_i18n::tr;
use nmd_protocol::chat::SlashCommand;

/// Runtime capability flags controlling which client-side built-in slash commands are active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClientCommandCapabilities {
    pub allow_reset: bool,
    pub allow_fork: bool,
    pub allow_resume: bool,
    pub allow_import: bool,
    pub allow_side: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResetCommandKind {
    New,
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SideCommandKind {
    Btw,
    Side,
}

/// Parsed client-side built-in slash command ready for local execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClientSlashCommand {
    Reset(ResetCommandKind),
    Fork,
    Resume,
    Import,
    SideChat {
        kind: SideCommandKind,
        prompt: String,
    },
}

/// Resolved slash command entry distinguishing client built-ins from agent commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MergedSlashCommand {
    pub command: SlashCommand,
    pub is_builtin: bool,
}

/// Localized descriptions for built-in slash commands.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClientCommandDescriptions {
    pub new: String,
    pub clear: String,
    pub fork: String,
    pub resume: String,
    pub import: String,
    pub btw: String,
    pub side: String,
}

impl ClientCommandDescriptions {
    pub fn localized(cx: &App) -> Self {
        Self {
            new: tr!(cx, "composer.slash_cmd_new").to_string(),
            clear: tr!(cx, "composer.slash_cmd_clear").to_string(),
            fork: tr!(cx, "composer.slash_cmd_fork").to_string(),
            resume: tr!(cx, "composer.slash_cmd_resume").to_string(),
            import: tr!(cx, "composer.slash_cmd_import").to_string(),
            btw: tr!(cx, "composer.slash_cmd_btw").to_string(),
            side: tr!(cx, "composer.slash_cmd_side").to_string(),
        }
    }
}

/// Returns true when confirming this built-in command with Enter or click should run immediately
/// instead of inserting a trailing space for arguments.
pub(crate) fn is_immediate_builtin_command(name: &str) -> bool {
    let normalized = name.trim().trim_start_matches('/').to_ascii_lowercase();

    matches!(
        normalized.as_str(),
        "new" | "clear" | "fork" | "resume" | "import"
    )
}

/// Parses a composer draft into a built-in client slash command when enabled by `caps`.
pub(crate) fn parse_client_command(
    raw: &str,
    caps: ClientCommandCapabilities,
) -> Option<ClientSlashCommand> {
    let trimmed_start = raw.trim_start();
    let after_slash = trimmed_start.strip_prefix('/')?;

    let (token, rest) = match after_slash.find(char::is_whitespace) {
        Some(idx) => (&after_slash[..idx], after_slash[idx..].trim()),
        None => (after_slash, ""),
    };

    if token.is_empty() {
        return None;
    }

    let lower = token.to_ascii_lowercase();

    match lower.as_str() {
        "new" if caps.allow_reset && rest.is_empty() => {
            Some(ClientSlashCommand::Reset(ResetCommandKind::New))
        }
        "clear" if caps.allow_reset && rest.is_empty() => {
            Some(ClientSlashCommand::Reset(ResetCommandKind::Clear))
        }
        "fork" if caps.allow_fork && rest.is_empty() => Some(ClientSlashCommand::Fork),
        "resume" if caps.allow_resume && rest.is_empty() => Some(ClientSlashCommand::Resume),
        "import" if caps.allow_import && rest.is_empty() => Some(ClientSlashCommand::Import),
        "btw" if caps.allow_side => Some(ClientSlashCommand::SideChat {
            kind: SideCommandKind::Btw,
            prompt: rest.to_string(),
        }),
        "side" if caps.allow_side => Some(ClientSlashCommand::SideChat {
            kind: SideCommandKind::Side,
            prompt: rest.to_string(),
        }),
        _ => None,
    }
}

/// Merges active client built-in commands ahead of agent commands, deduplicating by lowercase name.
pub(crate) fn merge_slash_commands(
    agent_commands: &[SlashCommand],
    caps: ClientCommandCapabilities,
    descriptions: &ClientCommandDescriptions,
) -> Vec<MergedSlashCommand> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut merged: Vec<MergedSlashCommand> = Vec::new();

    let mut push_builtin = |name: &str, description: &str| {
        let key = name.to_ascii_lowercase();

        if seen.insert(key) {
            merged.push(MergedSlashCommand {
                command: SlashCommand::command(name, description),
                is_builtin: true,
            });
        }
    };

    if caps.allow_reset {
        push_builtin("new", &descriptions.new);
        push_builtin("clear", &descriptions.clear);
    }

    if caps.allow_fork {
        push_builtin("fork", &descriptions.fork);
    }

    if caps.allow_resume {
        push_builtin("resume", &descriptions.resume);
    }

    if caps.allow_import {
        push_builtin("import", &descriptions.import);
    }

    if caps.allow_side {
        push_builtin("btw", &descriptions.btw);
        push_builtin("side", &descriptions.side);
    }

    for cmd in agent_commands {
        let key = cmd.name.trim_start_matches('/').to_ascii_lowercase();

        if !key.is_empty() && seen.insert(key) {
            merged.push(MergedSlashCommand {
                command: cmd.clone(),
                is_builtin: false,
            });
        }
    }

    merged
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat::SlashCommand;

    use super::{
        ClientCommandCapabilities, ClientCommandDescriptions, ClientSlashCommand, ResetCommandKind,
        SideCommandKind, is_immediate_builtin_command, merge_slash_commands, parse_client_command,
    };

    fn all_caps() -> ClientCommandCapabilities {
        ClientCommandCapabilities {
            allow_reset: true,
            allow_fork: true,
            allow_resume: true,
            allow_import: true,
            allow_side: true,
        }
    }

    #[test]
    fn parse_client_command_handles_all_commands_and_capability_flags() {
        let caps = all_caps();

        assert_eq!(
            parse_client_command("/new", caps),
            Some(ClientSlashCommand::Reset(ResetCommandKind::New))
        );
        assert_eq!(
            parse_client_command("  /CLEAR  ", caps),
            Some(ClientSlashCommand::Reset(ResetCommandKind::Clear))
        );
        assert_eq!(parse_client_command("/new extra", caps), None);
        assert_eq!(
            parse_client_command("/fork", caps),
            Some(ClientSlashCommand::Fork)
        );
        assert_eq!(parse_client_command("/fork extra", caps), None);
        assert_eq!(
            parse_client_command("/resume", caps),
            Some(ClientSlashCommand::Resume)
        );
        assert_eq!(
            parse_client_command("/import", caps),
            Some(ClientSlashCommand::Import)
        );
        assert_eq!(
            parse_client_command("/btw what does this do?", caps),
            Some(ClientSlashCommand::SideChat {
                kind: SideCommandKind::Btw,
                prompt: "what does this do?".to_string(),
            })
        );
        assert_eq!(
            parse_client_command("/side", caps),
            Some(ClientSlashCommand::SideChat {
                kind: SideCommandKind::Side,
                prompt: String::new(),
            })
        );

        let default_active = ClientCommandCapabilities {
            allow_reset: true,
            allow_fork: true,
            allow_resume: true,
            allow_import: true,
            allow_side: false,
        };

        assert_eq!(parse_client_command("/btw question", default_active), None);
        assert_eq!(parse_client_command("/side question", default_active), None);
        assert_eq!(
            parse_client_command("/clear", ClientCommandCapabilities::default()),
            None
        );

        assert!(is_immediate_builtin_command("new"));
        assert!(is_immediate_builtin_command("clear"));
        assert!(is_immediate_builtin_command("fork"));
        assert!(is_immediate_builtin_command("resume"));
        assert!(is_immediate_builtin_command("import"));
        assert!(!is_immediate_builtin_command("btw"));
        assert!(!is_immediate_builtin_command("side"));
    }

    #[test]
    fn merge_slash_commands_orders_builtins_first_and_deduplicates_agent_collisions() {
        let caps = ClientCommandCapabilities {
            allow_reset: true,
            allow_fork: true,
            allow_resume: true,
            allow_import: false,
            allow_side: false,
        };

        let descriptions = ClientCommandDescriptions {
            new: "Start fresh".to_string(),
            clear: "Clear stream".to_string(),
            fork: "Branch chat".to_string(),
            resume: "Resume saved".to_string(),
            import: "Import external".to_string(),
            btw: "Side question".to_string(),
            side: "Side chat".to_string(),
        };

        let agent = vec![
            SlashCommand::command("clear", "Agent clear"),
            SlashCommand::command("compact", "Compact context"),
        ];

        let merged = merge_slash_commands(&agent, caps, &descriptions);

        let summary: Vec<(&str, bool, &str)> = merged
            .iter()
            .map(|entry| {
                (
                    entry.command.name.as_str(),
                    entry.is_builtin,
                    entry.command.description.as_str(),
                )
            })
            .collect();

        assert_eq!(
            summary,
            vec![
                ("new", true, "Start fresh"),
                ("clear", true, "Clear stream"),
                ("fork", true, "Branch chat"),
                ("resume", true, "Resume saved"),
                ("compact", false, "Compact context"),
            ]
        );
    }
}
