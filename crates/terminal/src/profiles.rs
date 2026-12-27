pub use nmd_base::shell::{format_shell_args as format_args, parse_shell_args as parse_args};

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::future::Future;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use nmd_base::id::TerminalProfileId;
use nmd_platform::fs::is_executable_file;
use nmd_platform::login_env::{LoginShellEnv, get_env_value};
use nmd_protocol::terminal::{TerminalProfile, TerminalProfileIcon, TerminalProfileSource};
use tokio::process::Command as AsyncCommand;
use tokio::runtime::Handle as TokioHandle;
use tokio::time::timeout;
use tracing::warn;

const WSL_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const IGNORED_WSL_DISTROS: &[&str] = &["docker-desktop", "docker-desktop-data"];

/// Target platform family for profile detection and command formatting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetPlatform {
    Windows,
    MacOs,
    Linux,
}

impl TargetPlatform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Linux
        }
    }
}

/// Decodes `wsl.exe -l -q` stdout across both UTF-16LE (older Windows builds
/// that ignore `WSL_UTF8=1`) and UTF-8, strips BOMs, deduplicates names, and
/// filters out Docker Desktop's internal distros.
pub fn parse_wsl_distro_list_output(bytes: &[u8]) -> Vec<String> {
    let decoded = if bytes.contains(&0) {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();

        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };

    let mut result = Vec::new();
    let mut seen = HashSet::new();

    for raw_line in decoded.lines() {
        let cleaned = raw_line.trim_start_matches('\u{FEFF}').trim();

        if cleaned.is_empty() {
            continue;
        }

        let lower = cleaned.to_ascii_lowercase();

        if IGNORED_WSL_DISTROS.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(cleaned.to_string()) {
            result.push(cleaned.to_string());
        }
    }

    result
}

/// Recognized shell families for escaping, integration, and platform-specific handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ShellKind {
    PowerShell,
    Cmd,
    Zsh,
    Bash,
    Fish,
    PosixSh,
    Other,
}

impl ShellKind {
    /// Classifies a shell executable path or command name into its shell family.
    pub fn from_command(command: &str) -> Self {
        match command_basename(command).to_ascii_lowercase().as_str() {
            "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => Self::PowerShell,
            "cmd" | "cmd.exe" => Self::Cmd,
            "zsh" | "zsh.exe" => Self::Zsh,
            "bash" | "bash.exe" => Self::Bash,
            "fish" | "fish.exe" => Self::Fish,
            "sh" | "sh.exe" => Self::PosixSh,
            _ => Self::Other,
        }
    }

    pub const fn is_powershell(self) -> bool {
        matches!(self, Self::PowerShell)
    }
}

/// Returns true when the command invokes Windows PowerShell or PowerShell 7.
#[cfg(windows)]
pub fn is_powershell_command(command: &str) -> bool {
    ShellKind::from_command(command).is_powershell()
}

/// Escapes a filesystem path for drag-and-drop insertion into the target shell.
pub fn escape_path_for_shell(path: &Path, shell_command: &str) -> String {
    let text = path.to_string_lossy();

    match ShellKind::from_command(shell_command) {
        ShellKind::PowerShell => {
            if !text.is_empty()
                && !text.chars().any(|c| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '\'' | '"' | '$' | '`' | '&' | ';' | '(' | ')' | '{' | '}'
                        )
                })
            {
                return text.into_owned();
            }

            format!("'{}'", text.replace('\'', "''"))
        }
        ShellKind::Cmd => {
            if !text.is_empty()
                && !text
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '&' | '|' | '<' | '>' | '^' | '"'))
            {
                return text.into_owned();
            }

            format!("\"{}\"", text.replace('"', "\\\""))
        }
        ShellKind::Zsh
        | ShellKind::Bash
        | ShellKind::Fish
        | ShellKind::PosixSh
        | ShellKind::Other => {
            // POSIX shells (zsh, bash, fish, sh, WSL)
            if !text.is_empty()
                && !text.chars().any(|c| {
                    c.is_whitespace()
                        || matches!(
                            c,
                            '\'' | '"'
                                | '\\'
                                | '$'
                                | '`'
                                | '&'
                                | '|'
                                | ';'
                                | '('
                                | ')'
                                | '<'
                                | '>'
                                | '*'
                                | '?'
                                | '['
                                | ']'
                        )
                })
            {
                return text.into_owned();
            }

            format!("'{}'", text.replace('\'', "'\\''"))
        }
    }
}

pub(crate) fn command_basename(command: &str) -> &str {
    command
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(command)
}

/// Merges auto-detected shell profiles with user-saved overrides and custom
/// profiles, preserving saved custom fields on detected IDs.
pub fn merge_profiles(
    detected: &[TerminalProfile],
    saved: &[TerminalProfile],
) -> Vec<TerminalProfile> {
    let saved_by_id: BTreeMap<&str, &TerminalProfile> = saved
        .iter()
        .map(|profile| (profile.id.as_str(), profile))
        .collect();
    let mut merged = Vec::with_capacity(detected.len() + saved.len());
    let mut emitted = HashSet::new();

    for base in detected {
        emitted.insert(base.id.as_str());

        if let Some(override_profile) = saved_by_id.get(base.id.as_str()) {
            merged.push((*override_profile).clone());
        } else {
            merged.push(base.clone());
        }
    }

    for profile in saved {
        if profile.source == TerminalProfileSource::Custom && emitted.insert(profile.id.as_str()) {
            merged.push(profile.clone());
        }
    }

    merged
}

/// Resolves the effective default profile: configured default if visible,
/// else the first visible profile, else the first available profile.
pub fn resolve_effective_default_profile<'a>(
    profiles: &'a [TerminalProfile],
    default_profile_id: Option<&TerminalProfileId>,
) -> Option<&'a TerminalProfile> {
    if let Some(id) = default_profile_id
        && let Some(found) = profiles
            .iter()
            .find(|profile| &profile.id == id && !profile.hidden)
    {
        return Some(found);
    }

    profiles
        .iter()
        .find(|profile| !profile.hidden)
        .or_else(|| profiles.first())
}

/// Detects available local shell profiles for the host OS.
///
/// Must be polled inside a Tokio runtime when async probes (such as WSL distro
/// discovery on Windows) need to run.
pub async fn detect_terminal_profiles() -> Vec<TerminalProfile> {
    let platform = TargetPlatform::current();
    let env_map: BTreeMap<String, String> = env::vars().collect();

    match platform {
        TargetPlatform::Windows => {
            detect_windows_profiles(
                &env_map,
                &|path| is_executable_file(Path::new(path)),
                &|executable| {
                    LoginShellEnv::resolve_executable(executable, &env_map)
                        .map(|path| path.to_string_lossy().into_owned())
                },
                |wsl_exe| {
                    let wsl = wsl_exe.to_string();
                    async move { probe_wsl_distros(&wsl).await }
                },
            )
            .await
        }
        TargetPlatform::MacOs | TargetPlatform::Linux => {
            detect_unix_profiles(platform, &env_map, &|path| {
                is_executable_file(Path::new(path))
            })
        }
    }
}

/// Injectable profile detection used by both production discovery and unit tests.
pub async fn detect_terminal_profiles_with<F, Fut>(
    platform: TargetPlatform,
    env_map: &BTreeMap<String, String>,
    is_executable: impl Fn(&str) -> bool,
    list_wsl_distros: F,
) -> Vec<TerminalProfile>
where
    F: Fn(&str) -> Fut,
    Fut: Future<Output = Vec<String>>,
{
    match platform {
        TargetPlatform::Windows => {
            detect_windows_profiles(
                env_map,
                &is_executable,
                &|executable| resolve_windows_path_with(executable, env_map, &is_executable),
                list_wsl_distros,
            )
            .await
        }
        TargetPlatform::MacOs | TargetPlatform::Linux => {
            detect_unix_profiles(platform, env_map, &is_executable)
        }
    }
}

fn detected_profile(
    id: impl Into<String>,
    name: impl Into<String>,
    command: String,
    args: Vec<String>,
    icon: TerminalProfileIcon,
) -> TerminalProfile {
    TerminalProfile {
        id: TerminalProfileId::from(id.into()),
        name: name.into(),
        command,
        args,
        starting_directory: None,
        env: BTreeMap::new(),
        icon,
        hidden: false,
        source: TerminalProfileSource::Detected,
        color_scheme_id: None,
    }
}

async fn detect_windows_profiles<F, Fut>(
    env_map: &BTreeMap<String, String>,
    is_executable: &impl Fn(&str) -> bool,
    resolve_in_path: &impl Fn(&str) -> Option<String>,
    list_wsl_distros: F,
) -> Vec<TerminalProfile>
where
    F: Fn(&str) -> Fut,
    Fut: Future<Output = Vec<String>>,
{
    let mut profiles = Vec::new();
    let system_root = get_env_value(env_map, "SystemRoot").unwrap_or("C:\\Windows");
    let program_files = get_env_value(env_map, "ProgramFiles").unwrap_or("C:\\Program Files");

    let pwsh = resolve_in_path("pwsh.exe").or_else(|| {
        let candidate = join_win(program_files, &["PowerShell", "7", "pwsh.exe"]);
        is_executable(&candidate).then_some(candidate)
    });

    if let Some(command) = pwsh {
        profiles.push(detected_profile(
            "detected:pwsh",
            "PowerShell 7",
            command,
            vec!["-NoLogo".to_string()],
            TerminalProfileIcon::Powershell,
        ));
    }

    let win_ps = resolve_in_path("powershell.exe").or_else(|| {
        let candidate = join_win(
            system_root,
            &["System32", "WindowsPowerShell", "v1.0", "powershell.exe"],
        );
        is_executable(&candidate).then_some(candidate)
    });

    if let Some(command) = win_ps {
        profiles.push(detected_profile(
            "detected:powershell",
            "Windows PowerShell",
            command,
            vec!["-NoLogo".to_string()],
            TerminalProfileIcon::Powershell,
        ));
    }

    let cmd_exe = get_env_value(env_map, "COMSPEC")
        .filter(|path| is_executable(path))
        .map(str::to_string)
        .or_else(|| resolve_in_path("cmd.exe"))
        .unwrap_or_else(|| join_win(system_root, &["System32", "cmd.exe"]));

    profiles.push(detected_profile(
        "detected:cmd",
        "Command Prompt",
        cmd_exe,
        Vec::new(),
        TerminalProfileIcon::Cmd,
    ));

    if let Some(command) = resolve_git_bash_path(env_map, is_executable, resolve_in_path) {
        profiles.push(detected_profile(
            "detected:git-bash",
            "Git Bash",
            command,
            vec!["--login".to_string(), "-i".to_string()],
            TerminalProfileIcon::Bash,
        ));
    }

    let wsl_exe = resolve_in_path("wsl.exe").or_else(|| {
        let candidate = join_win(system_root, &["System32", "wsl.exe"]);
        is_executable(&candidate).then_some(candidate)
    });

    if let Some(wsl_command) = wsl_exe {
        for distro in list_wsl_distros(&wsl_command).await {
            profiles.push(detected_profile(
                format!("detected:wsl:{distro}"),
                format!("{distro} (WSL)"),
                wsl_command.clone(),
                vec!["-d".to_string(), distro],
                TerminalProfileIcon::Wsl,
            ));
        }
    }

    profiles
}

fn detect_unix_profiles(
    platform: TargetPlatform,
    env_map: &BTreeMap<String, String>,
    is_executable: &impl Fn(&str) -> bool,
) -> Vec<TerminalProfile> {
    let mut candidates: Vec<String> = Vec::new();

    if let Some(shell) = env_map
        .get("SHELL")
        .filter(|value| !value.trim().is_empty())
    {
        candidates.push(shell.clone());
    }

    if platform == TargetPlatform::MacOs {
        for path in [
            "/bin/zsh",
            "/bin/bash",
            "/opt/homebrew/bin/fish",
            "/usr/local/bin/fish",
        ] {
            candidates.push(path.to_string());
        }
    } else {
        for path in [
            "/bin/bash",
            "/usr/bin/bash",
            "/bin/zsh",
            "/usr/bin/zsh",
            "/usr/bin/fish",
        ] {
            candidates.push(path.to_string());
        }
    }

    candidates.push("/bin/sh".to_string());
    let mut profiles = Vec::new();
    let mut seen_basenames = HashSet::new();

    for candidate in candidates {
        if candidate.is_empty() || !is_executable(&candidate) {
            continue;
        }

        let base = command_basename(&candidate).to_ascii_lowercase();

        if !seen_basenames.insert(base.clone()) {
            continue;
        }

        let args = if base == "sh" {
            Vec::new()
        } else {
            vec!["-l".to_string()]
        };

        profiles.push(detected_profile(
            format!("detected:{base}"),
            label_for_unix_shell(&base),
            candidate,
            args,
            icon_for_unix_shell(&base),
        ));
    }

    profiles
}

fn resolve_git_bash_path(
    env_map: &BTreeMap<String, String>,
    is_executable: &impl Fn(&str) -> bool,
    resolve_in_path: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let mut candidates = Vec::new();
    let program_files = get_env_value(env_map, "ProgramFiles").unwrap_or("C:\\Program Files");
    let program_files_x86 =
        get_env_value(env_map, "ProgramFiles(x86)").unwrap_or("C:\\Program Files (x86)");
    candidates.push(join_win(program_files, &["Git", "bin", "bash.exe"]));
    candidates.push(join_win(program_files_x86, &["Git", "bin", "bash.exe"]));

    if let Some(local_app_data) = get_env_value(env_map, "LOCALAPPDATA") {
        candidates.push(join_win(
            local_app_data,
            &["Programs", "Git", "bin", "bash.exe"],
        ));
    }

    if let Some(git_exe) = resolve_in_path("git.exe")
        && let Some(parent) = win_dirname(&git_exe)
        && let Some(root) = win_dirname(parent)
    {
        candidates.push(join_win(root, &["bin", "bash.exe"]));
    }

    candidates
        .into_iter()
        .find(|candidate| is_executable(candidate))
}

fn resolve_windows_path_with(
    executable: &str,
    env_map: &BTreeMap<String, String>,
    is_executable: &impl Fn(&str) -> bool,
) -> Option<String> {
    let path_value = env_map
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value.as_str())?;

    path_value
        .split(';')
        .filter(|dir| !dir.is_empty())
        .map(|dir| join_win(dir, &[executable]))
        .find(|full| is_executable(full))
}

fn join_win(base: &str, parts: &[&str]) -> String {
    let mut out = base.trim_end_matches(['\\', '/']).to_string();
    for part in parts {
        out.push('\\');
        out.push_str(part);
    }
    out
}

fn win_dirname(path: &str) -> Option<&str> {
    path.rsplit_once(['\\', '/']).map(|(dir, _)| dir)
}

fn icon_for_unix_shell(basename: &str) -> TerminalProfileIcon {
    match basename {
        "zsh" => TerminalProfileIcon::Zsh,
        "bash" => TerminalProfileIcon::Bash,
        "fish" => TerminalProfileIcon::Fish,
        _ => TerminalProfileIcon::Terminal,
    }
}

fn label_for_unix_shell(basename: &str) -> String {
    match basename {
        "zsh" => "Zsh".to_string(),
        "bash" => "Bash".to_string(),
        "fish" => "Fish".to_string(),
        "sh" => "POSIX Shell".to_string(),
        other => other.to_string(),
    }
}

async fn probe_wsl_distros(wsl_executable: &str) -> Vec<String> {
    if TokioHandle::try_current().is_err() {
        warn!("probe_wsl_distros called outside a Tokio runtime; skipping WSL probe");
        return Vec::new();
    }

    let mut cmd = AsyncCommand::new(wsl_executable);

    cmd.args(["-l", "-q"])
        .env("WSL_UTF8", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    nmd_platform::configure_no_window(cmd.as_std_mut());

    let Ok(Ok(output)) = timeout(WSL_PROBE_TIMEOUT, cmd.output()).await else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }

    parse_wsl_distro_list_output(&output.stdout)
}

#[cfg(test)]
mod tests {
    use futures::executor::block_on;

    use super::*;

    #[test]
    fn parses_wsl_utf16le_and_utf8_with_bom_and_docker_filter() {
        let raw_utf16 = "\u{FEFF}Ubuntu-24.04\r\ndocker-desktop\r\ndocker-desktop-data\r\nDebian\r\nUbuntu-24.04\r\n";
        let utf16_bytes: Vec<u8> = raw_utf16
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            parse_wsl_distro_list_output(&utf16_bytes),
            vec!["Ubuntu-24.04".to_string(), "Debian".to_string()]
        );

        let utf8 = "\u{FEFF}Arch\nDOCKER-DESKTOP\nFedora\n";
        assert_eq!(
            parse_wsl_distro_list_output(utf8.as_bytes()),
            vec!["Arch".to_string(), "Fedora".to_string()]
        );
    }

    #[test]
    fn quote_aware_arg_parser_and_formatter_roundtrip() {
        let parsed = parse_args(r#"-NoLogo -Command "echo \"hello world\"" 'a b'"#);
        assert_eq!(
            parsed,
            vec!["-NoLogo", "-Command", r#"echo "hello world""#, "a b"]
        );
        let formatted = format_args(&parsed);
        assert_eq!(parse_args(&formatted), parsed);

        let with_backslashes = vec![r"C:\Users\dev\script.ps1".to_string(), r"a\b".to_string()];
        let formatted_bs = format_args(&with_backslashes);
        assert_eq!(parse_args(&formatted_bs), with_backslashes);
    }

    #[test]
    fn shell_kind_classifies_common_shells() {
        assert_eq!(
            ShellKind::from_command(r"C:\Program Files\PowerShell\7\pwsh.exe"),
            ShellKind::PowerShell
        );
        assert_eq!(ShellKind::from_command("powershell"), ShellKind::PowerShell);
        assert_eq!(ShellKind::from_command("cmd.exe"), ShellKind::Cmd);
        assert_eq!(ShellKind::from_command("/bin/zsh"), ShellKind::Zsh);
        assert_eq!(ShellKind::from_command("/usr/bin/bash"), ShellKind::Bash);
        assert_eq!(
            ShellKind::from_command("/opt/homebrew/bin/fish"),
            ShellKind::Fish
        );
        assert_eq!(ShellKind::from_command("/bin/sh"), ShellKind::PosixSh);
        assert_eq!(ShellKind::from_command("/usr/bin/nu"), ShellKind::Other);
    }

    #[tokio::test]
    async fn detects_windows_and_unix_profiles_cleanly() {
        let mut win_env = BTreeMap::new();
        win_env.insert("SystemRoot".to_string(), "C:\\Windows".to_string());
        win_env.insert("ProgramFiles".to_string(), "C:\\Program Files".to_string());
        win_env.insert("PATH".to_string(), "C:\\Tools".to_string());

        let existing: HashSet<&str> = [
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
            "C:\\Windows\\System32\\cmd.exe",
            "C:\\Program Files\\Git\\bin\\bash.exe",
            "C:\\Windows\\System32\\wsl.exe",
        ]
        .into_iter()
        .collect();

        let profiles = detect_terminal_profiles_with(
            TargetPlatform::Windows,
            &win_env,
            |path| existing.contains(path),
            |_| async { vec!["Ubuntu".to_string()] },
        )
        .await;
        let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();

        assert_eq!(
            ids,
            vec![
                "detected:pwsh",
                "detected:powershell",
                "detected:cmd",
                "detected:git-bash",
                "detected:wsl:Ubuntu",
            ]
        );

        let mut mac_env = BTreeMap::new();
        mac_env.insert("SHELL".to_string(), "/opt/homebrew/bin/zsh".to_string());
        let mac_existing: HashSet<&str> =
            ["/opt/homebrew/bin/zsh", "/bin/zsh", "/bin/bash", "/bin/sh"]
                .into_iter()
                .collect();

        let mac_profiles = detect_terminal_profiles_with(
            TargetPlatform::MacOs,
            &mac_env,
            |path| mac_existing.contains(path),
            |_| async { Vec::new() },
        )
        .await;
        assert_eq!(mac_profiles.len(), 3);
        assert_eq!(mac_profiles[0].command, "/opt/homebrew/bin/zsh");
        assert_eq!(mac_profiles[0].args, vec!["-l"]);
        assert_eq!(mac_profiles[2].id.as_str(), "detected:sh");
        assert!(mac_profiles[2].args.is_empty());
    }

    #[test]
    fn probe_wsl_distros_does_not_panic_without_tokio_runtime() {
        let distros = block_on(probe_wsl_distros("wsl.exe"));
        assert!(distros.is_empty());
    }
}
