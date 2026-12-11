use std::collections::BTreeMap;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, str, thread};

use parking_lot::Mutex;
use tracing::warn;

const CACHE_TTL: Duration = Duration::from_secs(300);
const UNIX_SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

struct CachedEnv {
    platform: &'static str,
    captured_at: Instant,
    values: BTreeMap<String, String>,
}

struct LoginEnvCacheState {
    generation: u64,
    entry: Option<CachedEnv>,
}

static LOGIN_ENV_CACHE: Mutex<LoginEnvCacheState> = Mutex::new(LoginEnvCacheState {
    generation: 0,
    entry: None,
});

// Serializes cold-start and expired login-shell probes so concurrent callers share one subprocess.
static LOGIN_ENV_PROBE_LOCK: Mutex<()> = Mutex::new(());

/// Resolves and caches the user's login-shell environment variables for spawning CLI agents.
pub struct LoginShellEnv;

impl LoginShellEnv {
    /// Returns the merged process and login-shell environment for the current platform.
    pub fn resolve() -> BTreeMap<String, String> {
        Self::resolve_for_platform(current_platform())
    }

    /// Resolves environment variables for the specified platform key, reusing the cache
    /// when the caller targets the active host platform.
    pub fn resolve_for_platform(platform: &'static str) -> BTreeMap<String, String> {
        if let Some(cached) = cached_env_for_platform(platform) {
            return cached;
        }

        let _probe_guard = LOGIN_ENV_PROBE_LOCK.lock();

        let observed_generation = {
            let state = LOGIN_ENV_CACHE.lock();

            if let Some(cached) = state.entry.as_ref()
                && cached.platform == platform
                && cached.captured_at.elapsed() < CACHE_TTL
            {
                return cached.values.clone();
            }

            state.generation
        };

        let mut merged: BTreeMap<String, String> = env::vars().collect();

        if platform != "windows"
            && let Some(shell_vars) = capture_unix_login_shell_env()
        {
            for (key, value) in shell_vars {
                merged.insert(key, value);
            }
        }

        let mut state = LOGIN_ENV_CACHE.lock();

        if state.generation == observed_generation {
            state.entry = Some(CachedEnv {
                platform,
                captured_at: Instant::now(),
                values: merged.clone(),
            });
        }

        merged
    }

    /// Clears the cached login-shell environment snapshot.
    pub fn invalidate() {
        let mut state = LOGIN_ENV_CACHE.lock();

        state.generation = state.generation.wrapping_add(1);
        state.entry = None;
    }

    /// Locates an executable by absolute path or by scanning `PATH` in `env_map`.
    pub fn resolve_executable(
        command: &str,
        env_map: &BTreeMap<String, String>,
    ) -> Option<PathBuf> {
        let trimmed = command.trim();

        if trimmed.is_empty() {
            return None;
        }

        let candidate = Path::new(trimmed);

        if candidate.is_absolute() || trimmed.contains('/') || trimmed.contains('\\') {
            return resolve_candidate_path(candidate);
        }

        let path_value = env_map
            .get("PATH")
            .or_else(|| env_map.get("Path"))
            .or_else(|| {
                env_map
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                    .map(|(_, value)| value)
            })
            .map(String::as_str)?;

        for dir in env::split_paths(path_value) {
            let full = dir.join(trimmed);

            if let Some(resolved) = resolve_candidate_path(&full) {
                return Some(resolved);
            }
        }

        None
    }

    /// Unwraps Windows npm `.cmd` shim scripts into `(node_exe, script_path)` when detected.
    pub fn unwrap_windows_npm_shim(executable: &Path) -> Option<(PathBuf, PathBuf)> {
        let ext = executable.extension()?.to_str()?;

        if !ext.eq_ignore_ascii_case("cmd") {
            return None;
        }

        let content = fs::read_to_string(executable).ok()?;
        let parent = executable.parent()?;

        for line in content.lines() {
            if let Some(target_rel) = extract_dp0_js_target(line) {
                let target = parent.join(target_rel.replace('\\', "/"));

                if target.is_file() {
                    let bundled_node = parent.join("node.exe");

                    let node_bin = if bundled_node.is_file() {
                        bundled_node
                    } else {
                        PathBuf::from("node")
                    };

                    return Some((node_bin, target));
                }
            }
        }

        None
    }

    /// Unwraps Windows npm `.cmd` shim scripts into `(node_exe, script_path)` and resolves
    /// `node` against `env_map` when no sibling `node.exe` exists alongside the shim.
    pub fn unwrap_windows_npm_shim_with_env(
        executable: &Path,
        env_map: &BTreeMap<String, String>,
    ) -> Option<(PathBuf, PathBuf)> {
        let (node_bin, script_path) = Self::unwrap_windows_npm_shim(executable)?;

        let resolved_node = if node_bin == Path::new("node") {
            Self::resolve_executable("node", env_map).unwrap_or(node_bin)
        } else {
            node_bin
        };

        Some((resolved_node, script_path))
    }
}

fn cached_env_for_platform(platform: &'static str) -> Option<BTreeMap<String, String>> {
    let state = LOGIN_ENV_CACHE.lock();

    let cached = state.entry.as_ref()?;

    if cached.platform == platform && cached.captured_at.elapsed() < CACHE_TTL {
        Some(cached.values.clone())
    } else {
        None
    }
}

fn current_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

fn capture_unix_login_shell_env() -> Option<BTreeMap<String, String>> {
    if cfg!(windows) {
        return None;
    }

    let shell = env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());

    let mut command = Command::new(&shell);

    command.args(["-lc", "env -0"]);

    let stdout = run_command_with_timeout(&mut command, UNIX_SHELL_PROBE_TIMEOUT, &shell)?;

    Some(parse_nul_delimited_env(&stdout))
}

fn run_command_with_timeout(
    command: &mut Command,
    timeout: Duration,
    label: &str,
) -> Option<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout_pipe = child.stdout.take()?;

    // Drain stdout on a helper thread so a large shell environment cannot fill the OS pipe buffer
    // and deadlock `try_wait`.
    let reader_handle = thread::spawn(move || {
        let mut buf = Vec::new();

        let _ = stdout_pipe.read_to_end(&mut buf);

        buf
    });

    let deadline = Instant::now() + timeout;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }

                return reader_handle.join().ok();
            }
            Ok(None) => {
                let now = Instant::now();

                if now >= deadline {
                    warn!(
                        command = label,
                        timeout_ms = timeout.as_millis() as u64,
                        "login shell environment probe timed out; terminating subprocess"
                    );

                    let _ = child.kill();
                    let _ = child.wait();

                    return None;
                }

                thread::sleep(PROBE_WAIT_POLL_INTERVAL.min(deadline - now));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();

                return None;
            }
        }
    }
}

fn parse_nul_delimited_env(bytes: &[u8]) -> BTreeMap<String, String> {
    let mut parsed = BTreeMap::new();

    for entry in bytes.split(|&byte| byte == 0) {
        if entry.is_empty() {
            continue;
        }

        let Ok(text) = str::from_utf8(entry) else {
            continue;
        };

        if let Some((key, value)) = text.split_once('=')
            && !key.is_empty()
        {
            parsed.insert(key.to_string(), value.to_string());
        }
    }

    parsed
}

fn extract_dp0_js_target(line: &str) -> Option<&str> {
    let lower = line.to_ascii_lowercase();
    let start_marker = "\"%dp0%\\";
    let marker_idx = lower.find(start_marker)?;
    let rest_start = marker_idx + start_marker.len();
    let rest = &line[rest_start..];
    let end_quote = rest.find('"')?;
    let target = &rest[..end_quote];
    let target_lower = target.to_ascii_lowercase();

    if target_lower.ends_with(".js")
        || target_lower.ends_with(".mjs")
        || target_lower.ends_with(".cjs")
    {
        Some(target)
    } else {
        None
    }
}

#[cfg(windows)]
const WINDOWS_EXECUTABLE_EXTENSIONS: &[&str] = &[".exe", ".cmd", ".bat", ".com"];

#[cfg(windows)]
fn resolve_candidate_path(candidate: &Path) -> Option<PathBuf> {
    if has_windows_executable_extension(candidate) {
        return is_regular_file(candidate).then(|| candidate.to_path_buf());
    }

    for ext in WINDOWS_EXECUTABLE_EXTENSIONS {
        let with_ext = append_extension(candidate, ext);

        if is_regular_file(&with_ext) {
            return Some(with_ext);
        }
    }

    if is_windows_pe_file(candidate) {
        return Some(candidate.to_path_buf());
    }

    None
}

#[cfg(not(windows))]
fn resolve_candidate_path(candidate: &Path) -> Option<PathBuf> {
    is_executable_file(candidate).then(|| candidate.to_path_buf())
}

#[cfg(windows)]
fn has_windows_executable_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("exe")
                || ext.eq_ignore_ascii_case("cmd")
                || ext.eq_ignore_ascii_case("bat")
                || ext.eq_ignore_ascii_case("com")
        })
}

#[cfg(windows)]
fn append_extension(path: &Path, ext: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();

    os.push(ext);

    PathBuf::from(os)
}

#[cfg(windows)]
fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(windows)]
fn is_windows_pe_file(path: &Path) -> bool {
    if !is_regular_file(path) {
        return false;
    }

    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };

    let mut magic = [0u8; 2];

    file.read_exact(&mut magic).is_ok() && &magic == b"MZ"
}

#[cfg(not(windows))]
fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };

    #[cfg(unix)]
    {
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn parse_nul_delimited_env_handles_values_with_equals_and_invalid_entries() {
        let raw = b"FOO=bar\0EMPTY=\0=missing_key\0COMPLEX=a=b=c\0\xFF\xFE=bad\0\0";

        let parsed = parse_nul_delimited_env(raw);

        assert_eq!(parsed.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(parsed.get("EMPTY").map(String::as_str), Some(""));
        assert_eq!(parsed.get("COMPLEX").map(String::as_str), Some("a=b=c"));
        assert_eq!(parsed.len(), 3);
    }

    #[test]
    fn invalidate_clears_cached_entry_and_bumps_generation() {
        let before = LOGIN_ENV_CACHE.lock().generation;

        let _ = LoginShellEnv::resolve_for_platform("windows");

        assert!(LOGIN_ENV_CACHE.lock().entry.is_some());

        LoginShellEnv::invalidate();

        let state = LOGIN_ENV_CACHE.lock();

        assert!(state.entry.is_none());
        assert_ne!(state.generation, before);
    }

    #[test]
    fn run_command_with_timeout_returns_none_when_subprocess_exceeds_deadline() {
        let mut command = if cfg!(windows) {
            let mut cmd = Command::new("powershell");

            cmd.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 5"]);

            cmd
        } else {
            let mut cmd = Command::new("sh");

            cmd.args(["-c", "sleep 5"]);

            cmd
        };

        let started = Instant::now();
        let result = run_command_with_timeout(&mut command, Duration::from_millis(120), "sleep");

        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(windows)]
    fn env_with_path(dirs: &[&Path]) -> BTreeMap<String, String> {
        let joined = env::join_paths(dirs).expect("join PATH");

        let mut map = BTreeMap::new();

        map.insert("Path".to_string(), joined.to_string_lossy().into_owned());

        map
    }

    #[cfg(windows)]
    #[test]
    fn windows_resolve_skips_extensionless_posix_npm_shim_for_cmd() {
        let temp = TempDir::new().expect("temp dir");
        let bin_dir = temp.path().join("nodejs");

        fs::create_dir_all(&bin_dir).expect("create bin dir");

        fs::write(
            bin_dir.join("codex"),
            "#!/bin/sh\nexec node codex.js \"$@\"\n",
        )
        .expect("write posix shim");

        let cmd_path = bin_dir.join("codex.cmd");

        fs::write(&cmd_path, "@ECHO off\r\n").expect("write cmd shim");
        fs::write(bin_dir.join("codex.ps1"), "# ps1 shim\n").expect("write ps1 shim");

        let env_map = env_with_path(&[&bin_dir]);

        assert_eq!(
            LoginShellEnv::resolve_executable("codex", &env_map),
            Some(cmd_path.clone())
        );

        // Explicit path without extension should also prefer the runnable Windows shim.
        let explicit = bin_dir.join("codex").to_string_lossy().into_owned();

        assert_eq!(
            LoginShellEnv::resolve_executable(&explicit, &env_map),
            Some(cmd_path)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_resolve_prefers_exe_and_skips_posix_only_earlier_path_dir() {
        let temp = TempDir::new().expect("temp dir");
        let posix_only_dir = temp.path().join("git-usr-bin");
        let tools_dir = temp.path().join("tools");

        fs::create_dir_all(&posix_only_dir).expect("create posix dir");
        fs::create_dir_all(&tools_dir).expect("create tools dir");

        fs::write(posix_only_dir.join("codex"), "#!/bin/sh\necho hi\n").expect("write posix");

        let exe_path = tools_dir.join("codex.exe");

        fs::write(&exe_path, b"MZfake").expect("write exe");
        fs::write(tools_dir.join("codex.cmd"), "@ECHO off\r\n").expect("write cmd");

        let env_map = env_with_path(&[&posix_only_dir, &tools_dir]);

        assert_eq!(
            LoginShellEnv::resolve_executable("codex", &env_map),
            Some(exe_path)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_resolve_handles_dotted_names_and_unwraps_npm_shim_with_path_node() {
        let temp = TempDir::new().expect("temp dir");
        let node_dir = temp.path().join("node");
        let npm_dir = temp.path().join("npm");

        let pkg_dir = npm_dir
            .join("node_modules")
            .join("@openai")
            .join("codex")
            .join("bin");

        fs::create_dir_all(&node_dir).expect("create node dir");
        fs::create_dir_all(&pkg_dir).expect("create pkg dir");

        let node_exe = node_dir.join("node.exe");

        fs::write(&node_exe, b"MZnode").expect("write node");

        let py_exe = node_dir.join("python3.12.exe");

        fs::write(&py_exe, b"MZpy").expect("write py");

        let script = pkg_dir.join("codex.js");

        fs::write(&script, "console.log('ok');").expect("write script");

        let cmd_path = npm_dir.join("codex.cmd");

        fs::write(
            &cmd_path,
            "@ECHO off\r\n\"%_prog%\" \"%dp0%\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n",
        )
        .expect("write cmd");

        let env_map = env_with_path(&[&npm_dir, &node_dir]);

        assert_eq!(
            LoginShellEnv::resolve_executable("python3.12", &env_map),
            Some(py_exe)
        );

        let (resolved_node, resolved_script) =
            LoginShellEnv::unwrap_windows_npm_shim_with_env(&cmd_path, &env_map)
                .expect("unwrap shim");

        assert_eq!(resolved_node, node_exe);
        assert_eq!(resolved_script, script);
    }
}
