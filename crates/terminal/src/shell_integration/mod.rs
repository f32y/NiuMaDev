use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{env, fs, io, process};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tracing::warn;
use uuid::Uuid;

use crate::profiles::{TargetPlatform, command_basename};

pub const POWERSHELL_INTEGRATION_SCRIPT: &str = include_str!("scripts/nmt-integration.ps1");
pub const ZSH_INTEGRATION_SCRIPT: &str = include_str!("scripts/nmt-integration.zsh");
pub const BASH_INTEGRATION_SCRIPT: &str = include_str!("scripts/nmt-integration.bash");

/// Shell-specific launch arguments, environment overrides, and optional Unix
/// pre-spawn bootstrap line for OSC 133 / OSC 7 / `;K` integration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellIntegrationLaunch {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub bootstrap: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellKind {
    PowerShell,
    Zsh,
    Bash,
}

/// Encodes a PowerShell script as UTF-16LE Base64 for `-EncodedCommand`.
pub fn encode_powershell_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();

    STANDARD.encode(bytes)
}

/// Resolves shell integration launch overrides for the active host platform.
/// Returns `None` for unsupported shells or when non-interactive custom args
/// are present so user commands are never altered.
pub fn resolve_shell_integration(
    shell: &str,
    args: &[String],
    data_dir: Option<&Path>,
) -> Option<ShellIntegrationLaunch> {
    let env_map: BTreeMap<String, String> = env::vars().collect();

    resolve_shell_integration_for_platform(
        shell,
        args,
        TargetPlatform::current(),
        &env_map,
        data_dir,
    )
}

/// Testable entry point parameterized by platform and environment map.
pub fn resolve_shell_integration_for_platform(
    shell: &str,
    args: &[String],
    platform: TargetPlatform,
    env_map: &BTreeMap<String, String>,
    data_dir: Option<&Path>,
) -> Option<ShellIntegrationLaunch> {
    let kind = classify_shell(shell)?;

    match kind {
        ShellKind::PowerShell => {
            if !has_only_safe_powershell_args(args) {
                return None;
            }

            static ENCODED: OnceLock<String> = OnceLock::new();

            let mut launch_args = args.to_vec();

            launch_args.push("-NoExit".to_string());
            launch_args.push("-EncodedCommand".to_string());

            launch_args.push(
                ENCODED
                    .get_or_init(|| encode_powershell_command(POWERSHELL_INTEGRATION_SCRIPT))
                    .clone(),
            );

            Some(ShellIntegrationLaunch {
                args: launch_args,
                env: Vec::new(),
                bootstrap: None,
            })
        }
        ShellKind::Zsh => {
            // ConPTY does not support pre-spawn ECHO-off bootstrap injection.
            if platform == TargetPlatform::Windows || !has_only_safe_posix_args(args) {
                return None;
            }

            let script_path = materialize_script(
                data_dir,
                "zsh",
                "nmt-integration.zsh",
                ZSH_INTEGRATION_SCRIPT,
            )?;

            let mut launch_args = Vec::new();

            if is_login_requested(args) {
                launch_args.push("-l".to_string());
            }

            launch_args.extend(
                ["-f", "+Z", "-o", "histignorespace"]
                    .into_iter()
                    .map(str::to_string),
            );

            Some(ShellIntegrationLaunch {
                args: launch_args,
                env: Vec::new(),
                bootstrap: Some(bootstrap_line(&script_path)),
            })
        }
        ShellKind::Bash => {
            if platform == TargetPlatform::Windows || !has_only_safe_posix_args(args) {
                return None;
            }

            let script_path = materialize_script(
                data_dir,
                "bash",
                "nmt-integration.bash",
                BASH_INTEGRATION_SCRIPT,
            )?;

            let mut launch_args = Vec::new();

            if is_login_requested(args) {
                launch_args.push("--login".to_string());
            }

            launch_args.push("--norc".to_string());
            launch_args.push("--noprofile".to_string());

            let mut launch_env = vec![("HISTCONTROL".to_string(), "ignorespace".to_string())];

            if let Some(saved) = env_map.get("HISTCONTROL") {
                launch_env.push(("NMT_SAVED_HISTCONTROL".to_string(), saved.clone()));
            }

            Some(ShellIntegrationLaunch {
                args: launch_args,
                env: launch_env,
                bootstrap: Some(bootstrap_line(&script_path)),
            })
        }
    }
}

fn classify_shell(shell: &str) -> Option<ShellKind> {
    match command_basename(shell).to_ascii_lowercase().as_str() {
        "pwsh" | "pwsh.exe" | "powershell" | "powershell.exe" => Some(ShellKind::PowerShell),
        "zsh" => Some(ShellKind::Zsh),
        "bash" | "bash.exe" => Some(ShellKind::Bash),
        _ => None,
    }
}

fn has_only_safe_powershell_args(args: &[String]) -> bool {
    args.iter().all(|arg| arg.eq_ignore_ascii_case("-nologo"))
}

fn has_only_safe_posix_args(args: &[String]) -> bool {
    args.iter()
        .all(|arg| matches!(arg.as_str(), "-l" | "--login" | "-i" | "--interactive"))
}

fn is_login_requested(args: &[String]) -> bool {
    args.iter()
        .any(|arg| matches!(arg.as_str(), "-l" | "--login"))
}

fn bootstrap_line(script: &Path) -> String {
    let quoted = format!("'{}'", script.to_string_lossy().replace('\'', "'\\''"));

    format!(" source {quoted}\n")
}

fn materialize_script(
    data_dir: Option<&Path>,
    shell: &str,
    file_name: &str,
    contents: &str,
) -> Option<PathBuf> {
    let base_dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| env::temp_dir().join("niumaterm-shell-integration"));

    let target_dir = base_dir.join("shell-integration").join(shell);
    let target_path = target_dir.join(file_name);

    if let Err(error) = write_file_atomically(&target_dir, &target_path, contents.as_bytes()) {
        warn!(shell, "shell integration script write failed: {error}");

        return None;
    }

    Some(target_path)
}

fn write_file_atomically(dir: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    fs::create_dir_all(dir)?;

    if fs::read(target).ok().as_deref() == Some(bytes) {
        return Ok(());
    }

    let tmp_name = format!(
        ".{}.{}.{}.tmp",
        target
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("script"),
        process::id(),
        Uuid::new_v4().simple()
    );

    let tmp_path = dir.join(tmp_name);

    fs::write(&tmp_path, bytes)?;

    if let Err(error) = fs::rename(&tmp_path, target) {
        // Windows rename fails if the target already exists; replace cleanly.
        let _ = fs::remove_file(target);

        if let Err(retry_error) = fs::rename(&tmp_path, target) {
            let _ = fs::remove_file(&tmp_path);

            return Err(if retry_error.kind() == io::ErrorKind::NotFound {
                error
            } else {
                retry_error
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_integration_allows_nologo_and_skips_custom_commands() {
        let env_map = BTreeMap::new();

        let resolved = resolve_shell_integration_for_platform(
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            &["-NoLogo".to_string()],
            TargetPlatform::Windows,
            &env_map,
            None,
        )
        .expect("pwsh with -NoLogo should activate integration");

        assert_eq!(resolved.args[0], "-NoLogo");
        assert_eq!(resolved.args[1], "-NoExit");
        assert_eq!(resolved.args[2], "-EncodedCommand");
        assert!(resolved.bootstrap.is_none());

        let skipped = resolve_shell_integration_for_platform(
            "pwsh.exe",
            &["-Command".to_string(), "echo hi".to_string()],
            TargetPlatform::Windows,
            &env_map,
            None,
        );

        assert!(skipped.is_none());
    }

    #[test]
    fn zsh_and_bash_integration_write_scripts_and_preserve_login_flag() {
        let dir = tempfile::tempdir().unwrap();

        let mut env_map = BTreeMap::new();

        env_map.insert("HISTCONTROL".to_string(), "ignoredups".to_string());

        let zsh = resolve_shell_integration_for_platform(
            "/bin/zsh",
            &["-l".to_string()],
            TargetPlatform::MacOs,
            &env_map,
            Some(dir.path()),
        )
        .expect("zsh -l should activate integration");

        assert_eq!(zsh.args, vec!["-l", "-f", "+Z", "-o", "histignorespace"]);
        assert!(zsh.bootstrap.as_deref().unwrap().starts_with(" source '"));
        assert!(
            dir.path()
                .join("shell-integration")
                .join("zsh")
                .join("nmt-integration.zsh")
                .is_file()
        );

        let bash = resolve_shell_integration_for_platform(
            "/bin/bash",
            &["--login".to_string(), "-i".to_string()],
            TargetPlatform::Linux,
            &env_map,
            Some(dir.path()),
        )
        .expect("bash --login -i should activate integration");

        assert_eq!(bash.args, vec!["--login", "--norc", "--noprofile"]);
        assert!(
            bash.env
                .contains(&("HISTCONTROL".to_string(), "ignorespace".to_string()))
        );
        assert!(bash.env.contains(&(
            "NMT_SAVED_HISTCONTROL".to_string(),
            "ignoredups".to_string()
        )));

        let custom_bash = resolve_shell_integration_for_platform(
            "/bin/bash",
            &["-c".to_string(), "ls".to_string()],
            TargetPlatform::Linux,
            &env_map,
            Some(dir.path()),
        );

        assert!(custom_bash.is_none());
    }
}
