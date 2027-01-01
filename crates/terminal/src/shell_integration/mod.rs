use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{env, fs, io};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nmd_platform::fs::{AtomicWriteOptions, write_file_atomically as write_atomic_with_options};
use tracing::warn;

use crate::profiles::{ShellKind, TargetPlatform};

pub const POWERSHELL_INTEGRATION_SCRIPT: &str = include_str!("scripts/nmd-integration.ps1");
pub const ZSH_INTEGRATION_SCRIPT: &str = include_str!("scripts/nmd-integration.zsh");
pub const BASH_INTEGRATION_SCRIPT: &str = include_str!("scripts/nmd-integration.bash");

const ZSH_SHIM_ZSHENV: &str = include_str!("scripts/zshenv");
const ZSH_SHIM_ZPROFILE: &str = include_str!("scripts/zprofile");
const ZSH_SHIM_ZSHRC: &str = include_str!("scripts/zshrc");
const ZSH_SHIM_ZLOGIN: &str = include_str!("scripts/zlogin");

/// Shell-specific launch arguments, environment overrides, and optional Unix
/// pre-spawn bootstrap line for OSC 133 / OSC 7 / `;K` integration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellIntegrationLaunch {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub bootstrap: Option<String>,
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
    match ShellKind::from_command(shell) {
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
            if platform == TargetPlatform::Windows || !has_only_safe_posix_args(args) {
                return None;
            }

            let zdotdir = materialize_zsh_zdotdir(data_dir)?;
            let zdotdir_str = zdotdir.to_string_lossy().into_owned();
            let mut launch_env = vec![
                ("ZDOTDIR".to_string(), zdotdir_str.clone()),
                ("NMD_ZSH_ZDOTDIR".to_string(), zdotdir_str),
            ];

            if let Some(orig) = env_map.get("ZDOTDIR") {
                launch_env.push(("NMD_ORIG_ZDOTDIR".to_string(), orig.clone()));
                launch_env.push(("NMD_ORIG_ZDOTDIR_SET".to_string(), "1".to_string()));
            } else {
                launch_env.push(("NMD_ORIG_ZDOTDIR_SET".to_string(), "0".to_string()));
            }

            Some(ShellIntegrationLaunch {
                args: args.to_vec(),
                env: launch_env,
                bootstrap: None,
            })
        }
        ShellKind::Bash => {
            if platform == TargetPlatform::Windows || !has_only_safe_posix_args(args) {
                return None;
            }

            let script_path = materialize_script(
                data_dir,
                "bash",
                "nmd-integration.bash",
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
                launch_env.push(("NMD_SAVED_HISTCONTROL".to_string(), saved.clone()));
            }

            Some(ShellIntegrationLaunch {
                args: launch_args,
                env: launch_env,
                bootstrap: Some(bootstrap_line(&script_path)),
            })
        }
        ShellKind::Cmd | ShellKind::Fish | ShellKind::PosixSh | ShellKind::Other => None,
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

fn integration_shell_dir(data_dir: Option<&Path>, shell: &str) -> PathBuf {
    let base_dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| env::temp_dir().join("niumadev-shell-integration"));
    base_dir.join("shell-integration").join(shell)
}

fn materialize_zsh_zdotdir(data_dir: Option<&Path>) -> Option<PathBuf> {
    let target_dir = integration_shell_dir(data_dir, "zsh");

    for (file_name, contents) in [
        (".zshenv", ZSH_SHIM_ZSHENV),
        (".zprofile", ZSH_SHIM_ZPROFILE),
        (".zshrc", ZSH_SHIM_ZSHRC),
        (".zlogin", ZSH_SHIM_ZLOGIN),
        ("nmd-integration.zsh", ZSH_INTEGRATION_SCRIPT),
    ] {
        let target_path = target_dir.join(file_name);

        if let Err(error) = write_file_atomically(&target_dir, &target_path, contents.as_bytes()) {
            warn!(
                shell = "zsh",
                file = file_name,
                "shell integration script write failed: {error}"
            );
            return None;
        }
    }

    Some(target_dir)
}

fn materialize_script(
    data_dir: Option<&Path>,
    shell: &str,
    file_name: &str,
    contents: &str,
) -> Option<PathBuf> {
    let target_dir = integration_shell_dir(data_dir, shell);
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

    write_atomic_with_options(
        target,
        bytes,
        AtomicWriteOptions {
            retry_remove_on_rename_err: true,
            ..AtomicWriteOptions::default()
        },
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    use super::*;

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

        let expected_zdotdir = dir
            .path()
            .join("shell-integration")
            .join("zsh")
            .to_string_lossy()
            .into_owned();

        assert_eq!(zsh.args, vec!["-l"]);
        assert!(zsh.bootstrap.is_none());
        assert!(
            zsh.env
                .contains(&("ZDOTDIR".to_string(), expected_zdotdir.clone()))
        );
        assert!(
            zsh.env
                .contains(&("NMD_ZSH_ZDOTDIR".to_string(), expected_zdotdir))
        );
        assert!(
            zsh.env
                .contains(&("NMD_ORIG_ZDOTDIR_SET".to_string(), "0".to_string()))
        );
        assert!(!zsh.env.iter().any(|(k, _)| k == "NMD_ORIG_ZDOTDIR"));

        for name in [
            ".zshenv",
            ".zprofile",
            ".zshrc",
            ".zlogin",
            "nmd-integration.zsh",
        ] {
            assert!(
                dir.path()
                    .join("shell-integration")
                    .join("zsh")
                    .join(name)
                    .is_file(),
                "expected zsh integration file {name}"
            );
        }

        env_map.insert("ZDOTDIR".to_string(), "/custom/zdotdir".to_string());

        let zsh_with_orig = resolve_shell_integration_for_platform(
            "/bin/zsh",
            &[],
            TargetPlatform::MacOs,
            &env_map,
            Some(dir.path()),
        )
        .expect("zsh with custom ZDOTDIR should activate integration");

        assert!(zsh_with_orig.args.is_empty());
        assert!(zsh_with_orig.bootstrap.is_none());
        assert!(zsh_with_orig.env.contains(&(
            "NMD_ORIG_ZDOTDIR".to_string(),
            "/custom/zdotdir".to_string()
        )));
        assert!(
            zsh_with_orig
                .env
                .contains(&("NMD_ORIG_ZDOTDIR_SET".to_string(), "1".to_string()))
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
            "NMD_SAVED_HISTCONTROL".to_string(),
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

    #[test]
    fn zsh_zdotdir_shims_preserve_rcs_history_and_user_zdotdir() {
        if TargetPlatform::current() == TargetPlatform::Windows || !Path::new("/bin/zsh").is_file()
        {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let xdg = home.join(".config").join("zsh");
        fs::create_dir_all(&xdg).unwrap();

        fs::write(
            home.join(".zshenv"),
            format!("export ZDOTDIR='{}'\n", xdg.to_string_lossy()),
        )
        .unwrap();

        fs::write(xdg.join(".zprofile"), "NMD_TEST_ZPROFILE=1\n").unwrap();

        fs::write(
            xdg.join(".zshrc"),
            "HISTFILE=$ZDOTDIR/.zsh_history\nHISTSIZE=100\nSAVEHIST=100\nNMD_TEST_ZSHRC=1\n",
        )
        .unwrap();

        fs::write(xdg.join(".zlogin"), "NMD_TEST_ZLOGIN=1\n").unwrap();
        fs::write(xdg.join(".zsh_history"), "echo hist_from_disk\n").unwrap();

        let env_map = BTreeMap::new();

        let launch = resolve_shell_integration_for_platform(
            "/bin/zsh",
            &["-l".to_string()],
            TargetPlatform::current(),
            &env_map,
            Some(dir.path()),
        )
        .expect("zsh integration should resolve");

        // Production launches do not pass `+Z`; the piped non-PTY test adds `+Z -s`
        // only so Zsh reads the test commands from piped stdin instead of `/dev/tty`.
        let mut cmd = Command::new("/bin/zsh");

        cmd.args(&launch.args)
            .args(["-i", "+Z", "-s"])
            .env_clear()
            .env("PATH", env::var("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        for (key, value) in &launch.env {
            cmd.env(key, value);
        }

        let mut child = cmd.spawn().expect("spawn /bin/zsh");

        {
            let mut stdin = child.stdin.take().expect("stdin pipe");

            writeln!(
                stdin,
                "[[ -o rcs ]] && echo RCS_ON; echo FILES:$NMD_TEST_ZPROFILE:$NMD_TEST_ZSHRC:$NMD_TEST_ZLOGIN; echo ZDOT:$ZDOTDIR; echo HIST:$HISTFILE; fc -l 1 10; echo NEW_HIST_LINE; exit"
            )
            .unwrap();
        }

        let output = child.wait_with_output().expect("wait for zsh");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let expected_xdg = xdg.to_string_lossy();
        let expected_hist = xdg.join(".zsh_history");

        assert!(stdout.contains("RCS_ON"), "stdout: {stdout}");
        assert!(stdout.contains("FILES:1:1:1"), "stdout: {stdout}");
        assert!(
            stdout.contains(&format!("ZDOT:{expected_xdg}")),
            "stdout: {stdout}"
        );
        assert!(
            stdout.contains(&format!("HIST:{}", expected_hist.to_string_lossy())),
            "stdout: {stdout}"
        );
        assert!(stdout.contains("hist_from_disk"), "stdout: {stdout}");

        let saved = fs::read_to_string(&expected_hist).unwrap();
        assert!(
            saved.contains("echo NEW_HIST_LINE"),
            "expected new history saved on exit, got: {saved:?}"
        );

        // Also verify default HOME (no ZDOTDIR set, no ~/.zshrc) redirects macOS /etc/zshrc
        // HISTFILE away from the shim directory back to $HOME/.zsh_history.
        let default_home = dir.path().join("default-home");
        fs::create_dir_all(&default_home).unwrap();
        fs::write(default_home.join(".zsh_history"), "echo stock_hist\n").unwrap();

        let mut stock_cmd = Command::new("/bin/zsh");

        stock_cmd
            .args(&launch.args)
            .args(["-i", "+Z", "-s"])
            .env_clear()
            .env("PATH", env::var("PATH").unwrap_or_default())
            .env("HOME", &default_home)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        for (key, value) in &launch.env {
            stock_cmd.env(key, value);
        }

        let mut stock_child = stock_cmd.spawn().expect("spawn stock /bin/zsh");

        {
            let mut stdin = stock_child.stdin.take().expect("stdin pipe");

            writeln!(
                stdin,
                "echo ZDOTSET=$(( $+parameters[ZDOTDIR] )); echo HIST:${{HISTFILE-}}; fc -l 1 10; exit"
            )
            .unwrap();
        }

        let stock_out = stock_child.wait_with_output().expect("wait for stock zsh");
        let stock_stdout = String::from_utf8_lossy(&stock_out.stdout);
        assert!(
            stock_stdout.contains("ZDOTSET=0"),
            "expected ZDOTDIR unset, stdout: {stock_stdout}"
        );

        if TargetPlatform::current() == TargetPlatform::MacOs {
            assert!(
                stock_stdout.contains(&format!(
                    "HIST:{}",
                    default_home.join(".zsh_history").to_string_lossy()
                )),
                "stdout: {stock_stdout}"
            );
            assert!(
                stock_stdout.contains("stock_hist"),
                "expected stock ~/.zsh_history loaded, stdout: {stock_stdout}"
            );
        }
    }
}
