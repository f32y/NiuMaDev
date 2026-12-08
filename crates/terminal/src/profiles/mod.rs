use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use std::{env, fs, mem};

use nmt_protocol::id::TerminalProfileId;
use nmt_protocol::terminal::{TerminalProfile, TerminalProfileIcon, TerminalProfileSource};
use parking_lot::Mutex;
use tokio::process::Command as AsyncCommand;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing::warn;

use crate::pty::resolve_cwd;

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

/// Quote-aware argument tokenizer supporting single quotes, double quotes, and
/// backslash escapes inside double quotes or unquoted spans.
pub fn parse_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\'
                    && let Some(&next) = chars.peek()
                    && matches!(next, '"' | '\\')
                {
                    chars.next();
                    current.push(next);
                } else {
                    current.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(mem::take(&mut current));

                        in_token = false;
                    }
                }
                '\\' => {
                    if let Some(&next) = chars.peek()
                        && (next.is_whitespace() || matches!(next, '"' | '\'' | '\\'))
                    {
                        chars.next();
                        current.push(next);
                    } else {
                        current.push('\\');
                    }

                    in_token = true;
                }
                _ => {
                    current.push(ch);

                    in_token = true;
                }
            },
        }
    }

    if in_token {
        args.push(current);
    }

    args
}

/// Formats argument vectors into a display string compatible with `parse_args`.
pub fn format_args(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            if !arg.is_empty()
                && !arg
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\''))
            {
                arg.clone()
            } else {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");

                format!("\"{escaped}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Returns true when the command invokes Windows PowerShell or PowerShell 7.
pub fn is_powershell_command(command: &str) -> bool {
    let base = command_basename(command).to_ascii_lowercase();

    matches!(
        base.as_str(),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe"
    )
}

/// Escapes a filesystem path for drag-and-drop insertion into the target shell.
pub fn escape_path_for_shell(path: &Path, shell_command: &str) -> String {
    let text = path.to_string_lossy();
    let base = command_basename(shell_command).to_ascii_lowercase();

    if matches!(
        base.as_str(),
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe"
    ) {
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

        return format!("'{}'", text.replace('\'', "''"));
    }

    if matches!(base.as_str(), "cmd" | "cmd.exe") {
        if !text.is_empty()
            && !text
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '&' | '|' | '<' | '>' | '^' | '"'))
        {
            return text.into_owned();
        }

        return format!("\"{}\"", text.replace('"', "\\\""));
    }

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

    detect_terminal_profiles_with(platform, &env_map, default_is_executable, |wsl_exe| {
        let wsl = wsl_exe.to_string();

        async move { probe_wsl_distros(&wsl).await }
    })
    .await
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
            detect_windows_profiles(env_map, &is_executable, list_wsl_distros).await
        }
        TargetPlatform::MacOs | TargetPlatform::Linux => {
            detect_unix_profiles(platform, env_map, &is_executable)
        }
    }
}

async fn detect_windows_profiles<F, Fut>(
    env_map: &BTreeMap<String, String>,
    is_executable: &impl Fn(&str) -> bool,
    list_wsl_distros: F,
) -> Vec<TerminalProfile>
where
    F: Fn(&str) -> Fut,
    Fut: Future<Output = Vec<String>>,
{
    let mut profiles = Vec::new();

    let system_root = env_ci(env_map, "SystemRoot").unwrap_or("C:\\Windows");
    let program_files = env_ci(env_map, "ProgramFiles").unwrap_or("C:\\Program Files");

    let pwsh =
        find_in_path("pwsh.exe", env_map, TargetPlatform::Windows, is_executable).or_else(|| {
            let candidate = join_win(program_files, &["PowerShell", "7", "pwsh.exe"]);

            is_executable(&candidate).then_some(candidate)
        });

    if let Some(command) = pwsh {
        profiles.push(TerminalProfile {
            id: TerminalProfileId::from("detected:pwsh"),
            name: "PowerShell 7".to_string(),
            command,
            args: vec!["-NoLogo".to_string()],
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Powershell,
            hidden: false,
            source: TerminalProfileSource::Detected,
            color_scheme_id: None,
        });
    }

    let win_ps = find_in_path(
        "powershell.exe",
        env_map,
        TargetPlatform::Windows,
        is_executable,
    )
    .or_else(|| {
        let candidate = join_win(
            system_root,
            &["System32", "WindowsPowerShell", "v1.0", "powershell.exe"],
        );

        is_executable(&candidate).then_some(candidate)
    });

    if let Some(command) = win_ps {
        profiles.push(TerminalProfile {
            id: TerminalProfileId::from("detected:powershell"),
            name: "Windows PowerShell".to_string(),
            command,
            args: vec!["-NoLogo".to_string()],
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Powershell,
            hidden: false,
            source: TerminalProfileSource::Detected,
            color_scheme_id: None,
        });
    }

    let cmd_exe = env_ci(env_map, "COMSPEC")
        .filter(|path| is_executable(path))
        .map(str::to_string)
        .or_else(|| find_in_path("cmd.exe", env_map, TargetPlatform::Windows, is_executable))
        .unwrap_or_else(|| join_win(system_root, &["System32", "cmd.exe"]));

    profiles.push(TerminalProfile {
        id: TerminalProfileId::from("detected:cmd"),
        name: "Command Prompt".to_string(),
        command: cmd_exe,
        args: Vec::new(),
        starting_directory: None,
        env: BTreeMap::new(),
        icon: TerminalProfileIcon::Cmd,
        hidden: false,
        source: TerminalProfileSource::Detected,
        color_scheme_id: None,
    });

    if let Some(command) = resolve_git_bash_path(env_map, is_executable) {
        profiles.push(TerminalProfile {
            id: TerminalProfileId::from("detected:git-bash"),
            name: "Git Bash".to_string(),
            command,
            args: vec!["--login".to_string(), "-i".to_string()],
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Bash,
            hidden: false,
            source: TerminalProfileSource::Detected,
            color_scheme_id: None,
        });
    }

    let wsl_exe =
        find_in_path("wsl.exe", env_map, TargetPlatform::Windows, is_executable).or_else(|| {
            let candidate = join_win(system_root, &["System32", "wsl.exe"]);

            is_executable(&candidate).then_some(candidate)
        });

    if let Some(wsl_command) = wsl_exe {
        for distro in list_wsl_distros(&wsl_command).await {
            profiles.push(TerminalProfile {
                id: TerminalProfileId::from(format!("detected:wsl:{distro}")),
                name: format!("{distro} (WSL)"),
                command: wsl_command.clone(),
                args: vec!["-d".to_string(), distro],
                starting_directory: None,
                env: BTreeMap::new(),
                icon: TerminalProfileIcon::Wsl,
                hidden: false,
                source: TerminalProfileSource::Detected,
                color_scheme_id: None,
            });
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

        profiles.push(TerminalProfile {
            id: TerminalProfileId::from(format!("detected:{base}")),
            name: label_for_unix_shell(&base),
            command: candidate,
            args,
            starting_directory: None,
            env: BTreeMap::new(),
            icon: icon_for_unix_shell(&base),
            hidden: false,
            source: TerminalProfileSource::Detected,
            color_scheme_id: None,
        });
    }

    profiles
}

fn resolve_git_bash_path(
    env_map: &BTreeMap<String, String>,
    is_executable: &impl Fn(&str) -> bool,
) -> Option<String> {
    let mut candidates = Vec::new();

    let program_files = env_ci(env_map, "ProgramFiles").unwrap_or("C:\\Program Files");

    let program_files_x86 =
        env_ci(env_map, "ProgramFiles(x86)").unwrap_or("C:\\Program Files (x86)");

    candidates.push(join_win(program_files, &["Git", "bin", "bash.exe"]));
    candidates.push(join_win(program_files_x86, &["Git", "bin", "bash.exe"]));

    if let Some(local_app_data) = env_ci(env_map, "LOCALAPPDATA") {
        candidates.push(join_win(
            local_app_data,
            &["Programs", "Git", "bin", "bash.exe"],
        ));
    }

    if let Some(git_exe) = find_in_path("git.exe", env_map, TargetPlatform::Windows, is_executable)
        && let Some(parent) = win_dirname(&git_exe)
        && let Some(root) = win_dirname(parent)
    {
        candidates.push(join_win(root, &["bin", "bash.exe"]));
    }

    candidates
        .into_iter()
        .find(|candidate| is_executable(candidate))
}

fn find_in_path(
    executable: &str,
    env_map: &BTreeMap<String, String>,
    platform: TargetPlatform,
    is_executable: &impl Fn(&str) -> bool,
) -> Option<String> {
    let path_value = env_ci(env_map, "PATH")?;

    let delimiter = if platform == TargetPlatform::Windows {
        ';'
    } else {
        ':'
    };

    for dir in path_value.split(delimiter) {
        if dir.is_empty() {
            continue;
        }

        let full = if platform == TargetPlatform::Windows {
            join_win(dir, &[executable])
        } else {
            format!("{}/{}", dir.trim_end_matches('/'), executable)
        };

        if is_executable(&full) {
            return Some(full);
        }
    }

    None
}

fn env_ci<'a>(env_map: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    env_map
        .get(key)
        .or_else(|| {
            env_map
                .iter()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
                .map(|(_, value)| value)
        })
        .map(String::as_str)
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

fn default_is_executable(candidate: &str) -> bool {
    let Ok(meta) = fs::metadata(candidate) else {
        return false;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        meta.is_file()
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

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(Ok(output)) = timeout(WSL_PROBE_TIMEOUT, cmd.output()).await else {
        return Vec::new();
    };

    if !output.status.success() {
        return Vec::new();
    }

    parse_wsl_distro_list_output(&output.stdout)
}

/// Single-flight cache for detected local shell profiles.
#[derive(Clone, Default)]
pub struct ProfileCatalog {
    state: Arc<Mutex<CatalogState>>,
}

#[derive(Default)]
struct CatalogState {
    cached: Option<Vec<TerminalProfile>>,
    in_flight: Option<Arc<Notify>>,
}

impl ProfileCatalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns cached detected profiles or runs one shared detection probe.
    pub async fn get_or_detect(&self) -> Vec<TerminalProfile> {
        loop {
            let wait_for = {
                let mut state = self.state.lock();

                if let Some(cached) = &state.cached {
                    return cached.clone();
                }

                if let Some(notify) = &state.in_flight {
                    Some(Arc::clone(notify))
                } else {
                    state.in_flight = Some(Arc::new(Notify::new()));

                    None
                }
            };

            if let Some(notify) = wait_for {
                notify.notified().await;

                continue;
            }

            let detected = detect_terminal_profiles().await;

            let notify = {
                let mut state = self.state.lock();

                state.cached = Some(detected.clone());

                state.in_flight.take()
            };

            if let Some(notify) = notify {
                notify.notify_waiters();
            }

            return detected;
        }
    }

    /// Invalidates cached profiles and runs a fresh detection probe.
    pub async fn refresh(&self) -> Vec<TerminalProfile> {
        self.state.lock().cached = None;

        self.get_or_detect().await
    }

    /// Returns cached profiles synchronously if detection has already completed.
    pub fn cached(&self) -> Option<Vec<TerminalProfile>> {
        self.state.lock().cached.clone()
    }
}

/// Resolves a profile's working directory against an optional workspace fallback.
pub fn resolve_profile_cwd(
    profile: &TerminalProfile,
    workspace_cwd: Option<&str>,
) -> Option<PathBuf> {
    let preferred = profile
        .starting_directory
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(workspace_cwd);

    resolve_cwd(preferred)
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
