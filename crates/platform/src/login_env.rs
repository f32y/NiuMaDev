//! Login-shell environment resolution, executable lookup, Windows npm shim unwrapping,
//! and platform-aware environment variable map helpers.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{env, fs, str, thread};

use gpui_tokio::run_blocking;
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tracing::warn;

use crate::dirs::current_os_tag;
#[cfg(not(windows))]
use crate::fs::is_executable_file;
#[cfg(windows)]
use crate::windows::env as windows_env;

const CACHE_TTL: Duration = Duration::from_secs(300);
const UNIX_SHELL_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Returns whether two environment variable names refer to the same variable on this platform
/// (case-insensitive on Windows, case-sensitive on Unix).
#[inline]
pub fn env_key_eq(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.eq_ignore_ascii_case(right)
    }

    #[cfg(not(windows))]
    {
        left == right
    }
}

/// Removes an environment variable from a map, matching case-insensitively on Windows so
/// mixed-case host entries cannot shadow an override or survive an unset.
pub fn remove_env_key(map: &mut BTreeMap<String, String>, key: &str) {
    #[cfg(windows)]
    {
        map.retain(|existing, _| !existing.eq_ignore_ascii_case(key));
    }

    #[cfg(not(windows))]
    {
        map.remove(key);
    }
}

/// Sets an environment variable in a map, first removing any case-variant on Windows so
/// iteration order cannot let a stale lowercase host variable overwrite an uppercase override.
pub fn set_env_key(
    map: &mut BTreeMap<String, String>,
    key: impl Into<String>,
    value: impl Into<String>,
) {
    let key = key.into();
    remove_env_key(map, &key);
    map.insert(key, value.into());
}

/// Looks up an environment variable value from a map (case-insensitively on Windows).
pub fn get_env_value<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    if let Some(exact) = map.get(key) {
        return Some(exact.as_str());
    }

    #[cfg(windows)]
    {
        map.iter()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }

    #[cfg(not(windows))]
    {
        None
    }
}

/// Returns whether a map contains an environment variable (case-insensitively on Windows).
pub fn contains_env_key(map: &BTreeMap<String, String>, key: &str) -> bool {
    get_env_value(map, key).is_some()
}

/// Applies unset names followed by overrides onto a child process environment map.
pub fn apply_env_overrides_and_unsets(
    base: &mut BTreeMap<String, String>,
    overrides: &BTreeMap<String, String>,
    unset_env: &[String],
) {
    for name in unset_env {
        remove_env_key(base, name);
    }
    for (name, value) in overrides {
        set_env_key(base, name.clone(), value.clone());
    }
}

/// Process-wide callback supplying extra Unix fallback `PATH` directories for a resolved `(home, platform)`.
pub type ExtraFallbackPathProvider = Arc<dyn Fn(&Path, &str) -> Vec<PathBuf> + Send + Sync>;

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

static EXTRA_FALLBACK_PATH_PROVIDER: Mutex<Option<ExtraFallbackPathProvider>> = Mutex::new(None);

// Serializes cold-start and expired login-shell probes so concurrent callers share one subprocess.
static LOGIN_ENV_PROBE_LOCK: Mutex<()> = Mutex::new(());

// Deduplicates concurrent async cold-start probes before dispatching to the blocking pool so
// only one OS worker thread executes the shell subprocess while peer async callers suspend.
static ASYNC_LOGIN_ENV_PROBE_LOCK: AsyncMutex<()> = AsyncMutex::const_new(());

/// Resolves and caches the user's login-shell environment variables for spawning CLI agents.
pub struct LoginShellEnv;

impl LoginShellEnv {
    /// Registers (or clears) a process-wide callback that supplies extra Unix fallback `PATH`
    /// directories given the login shell's `HOME` and platform tag, invalidating any cached env.
    pub fn set_extra_fallback_path_provider(provider: Option<ExtraFallbackPathProvider>) {
        *EXTRA_FALLBACK_PATH_PROVIDER.lock() = provider;
        Self::invalidate();
    }

    /// Returns the merged process and login-shell environment for the current platform.
    pub fn resolve() -> BTreeMap<String, String> {
        Self::resolve_for_platform(current_os_tag())
    }

    /// Async wrapper around `resolve()` that returns immediately on cache hit and offloads
    /// cold-start or expired login-shell subprocess probes to the active blocking pool with
    /// async singleflight deduplication.
    pub async fn resolve_async() -> BTreeMap<String, String> {
        let platform = current_os_tag();

        if let Some(cached) = cached_env_for_platform(platform) {
            return cached;
        }

        let _async_guard = ASYNC_LOGIN_ENV_PROBE_LOCK.lock().await;

        if let Some(cached) = cached_env_for_platform(platform) {
            return cached;
        }

        run_blocking(move || Self::resolve_for_platform(platform))
            .await
            .unwrap_or_else(|_| env::vars().collect())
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

        if platform != "windows" {
            if let Some(shell_vars) = capture_unix_login_shell_env() {
                for (key, value) in shell_vars {
                    merged.insert(key, value);
                }
            }

            augment_unix_fallback_path(&mut merged, platform);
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

        let expanded = expand_leading_tilde(trimmed, env_map);
        let candidate_str = expanded.as_deref().unwrap_or(trimmed);
        let candidate = Path::new(candidate_str);

        if candidate.is_absolute() || candidate_str.contains('/') || candidate_str.contains('\\') {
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

    /// On Windows, resolves a Windows npm `.cmd` shim into direct `node <script> <args...>`
    /// invocation; on non-Windows platforms returns `(resolved, args)` unchanged without touching
    /// the filesystem.
    pub fn prepare_command_with_windows_shim(
        resolved: PathBuf,
        args: Vec<String>,
        env_map: &BTreeMap<String, String>,
    ) -> (PathBuf, Vec<String>) {
        #[cfg(windows)]
        {
            if let Some((node_bin, script_path)) =
                Self::unwrap_windows_npm_shim_with_env(&resolved, env_map)
            {
                let mut wrapped = Vec::with_capacity(args.len() + 1);
                wrapped.push(script_path.to_string_lossy().into_owned());
                wrapped.extend(args);
                return (node_bin, wrapped);
            }
        }

        #[cfg(not(windows))]
        let _ = env_map;

        (resolved, args)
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

fn capture_unix_login_shell_env() -> Option<BTreeMap<String, String>> {
    if cfg!(windows) {
        return None;
    }

    // macOS ships `/bin/zsh` as default login shell; Linux systems often omit zsh.
    let fallback_shell = if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/bin/sh"
    };

    let shell = env::var("SHELL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| fallback_shell.to_string());
    let mut command = Command::new(&shell);
    command.args(["-lc", "env -0"]);
    let stdout = run_command_with_timeout(&mut command, UNIX_SHELL_PROBE_TIMEOUT, &shell)?;
    Some(parse_nul_delimited_env(&stdout))
}

fn expand_leading_tilde(raw: &str, env_map: &BTreeMap<String, String>) -> Option<String> {
    let rest = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))?;

    let env_lookup = |target: &str| {
        get_env_value(env_map, target)
            .map(str::trim)
            .filter(|val| !val.is_empty())
    };

    // Prioritize USERPROFILE on Windows so Git Bash/MSYS HOME does not override native home paths.
    let home = if cfg!(windows) {
        env_lookup("USERPROFILE").or_else(|| env_lookup("HOME"))
    } else {
        env_lookup("HOME").or_else(|| env_lookup("USERPROFILE"))
    }?;

    Some(Path::new(home).join(rest).to_string_lossy().into_owned())
}

fn augment_unix_fallback_path(env_map: &mut BTreeMap<String, String>, platform: &str) {
    let home = env_map
        .get("HOME")
        .map(String::as_str)
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from);

    let provider = EXTRA_FALLBACK_PATH_PROVIDER.lock().clone();

    let extra_home_dirs = match (home.as_deref(), provider) {
        (Some(home_dir), Some(cb)) => cb(home_dir, platform),
        _ => Vec::new(),
    };

    let candidates =
        unix_fallback_path_dirs_with_extra(home.as_deref(), platform, &extra_home_dirs);
    augment_path_with_existing_dirs(env_map, &candidates);
}

fn unix_fallback_path_dirs_with_extra(
    home: Option<&Path>,
    platform: &str,
    extra_home_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    if let Some(home) = home {
        dirs.push(home.join(".local").join("bin"));
        dirs.extend(extra_home_dirs.iter().cloned());
        dirs.push(home.join(".gemini").join("antigravity").join("bin"));
        dirs.push(home.join(".antigravity").join("antigravity").join("bin"));

        if platform == "macos" {
            dirs.push(
                home.join("Library")
                    .join("Application Support")
                    .join("Antigravity")
                    .join("bin"),
            );

            dirs.push(home.join("Library").join("pnpm"));
            dirs.push(home.join("Library").join("pnpm").join("bin"));
        } else {
            dirs.push(home.join(".local").join("share").join("pnpm"));
        }

        dirs.push(home.join(".cargo").join("bin"));
        dirs.push(home.join(".npm-global").join("bin"));
        dirs.push(home.join(".volta").join("bin"));
        dirs.push(home.join(".fnm").join("current").join("bin"));
        dirs.push(home.join(".local").join("share").join("mise").join("shims"));
        dirs.push(home.join(".asdf").join("shims"));
    }

    if platform == "macos" {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/opt/homebrew/sbin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/usr/local/sbin"));
    } else {
        dirs.push(PathBuf::from("/usr/local/bin"));
    }

    dirs
}

fn augment_path_with_existing_dirs(env_map: &mut BTreeMap<String, String>, candidates: &[PathBuf]) {
    let mut entries: Vec<PathBuf> = env_map
        .get("PATH")
        .map(|raw| {
            env::split_paths(raw)
                .filter(|path| !path.as_os_str().is_empty())
                .collect()
        })
        .unwrap_or_default();
    let initial_len = entries.len();

    for candidate in candidates {
        if !candidate.is_dir() {
            continue;
        }
        if entries.iter().any(|existing| existing == candidate) {
            continue;
        }

        entries.push(candidate.clone());
    }

    if entries.len() == initial_len {
        return;
    }
    if let Ok(joined) = env::join_paths(&entries) {
        env_map.insert("PATH".to_string(), joined.to_string_lossy().into_owned());
    }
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

fn resolve_candidate_path(candidate: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        windows_env::resolve_candidate_path(candidate)
    }

    #[cfg(not(windows))]
    {
        is_executable_file(candidate).then(|| candidate.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn augment_unix_fallback_path_appends_existing_dirs_without_reordering_or_duplicating() {
        let temp = TempDir::new().expect("temp dir");
        let existing_custom = temp.path().join("custom-first");
        let local_bin = temp.path().join(".local").join("bin");
        let agy_bin = temp.path().join(".gemini").join("antigravity").join("bin");

        let app_support_agy = temp
            .path()
            .join("Library")
            .join("Application Support")
            .join("Antigravity")
            .join("bin");

        fs::create_dir_all(&existing_custom).expect("create custom dir");
        fs::create_dir_all(&local_bin).expect("create local bin");
        fs::create_dir_all(&agy_bin).expect("create agy bin");
        fs::create_dir_all(&app_support_agy).expect("create app support agy bin");

        let initial_path = env::join_paths([&existing_custom, &agy_bin])
            .expect("join initial PATH")
            .to_string_lossy()
            .into_owned();
        let mut env_map = BTreeMap::new();
        env_map.insert(
            "HOME".to_string(),
            temp.path().to_string_lossy().into_owned(),
        );
        env_map.insert("PATH".to_string(), initial_path);
        augment_unix_fallback_path(&mut env_map, "macos");

        let resolved: Vec<PathBuf> = env::split_paths(env_map.get("PATH").expect("PATH")).collect();

        assert_eq!(resolved[0], existing_custom);
        assert_eq!(resolved[1], agy_bin);
        assert!(resolved.contains(&local_bin));
        assert!(resolved.contains(&app_support_agy));
        assert_eq!(
            resolved.iter().filter(|entry| **entry == agy_bin).count(),
            1,
            "existing fallback dir must not be duplicated"
        );
        assert!(
            !resolved.contains(&temp.path().join(".cargo").join("bin")),
            "non-existent fallback dir must not be added"
        );
    }

    #[test]
    fn resolve_executable_expands_leading_tilde_against_home() {
        let temp = TempDir::new().expect("temp dir");
        let local_bin = temp.path().join(".local").join("bin");
        fs::create_dir_all(&local_bin).expect("create local bin");

        #[cfg(windows)]
        let bin_path = {
            let path = local_bin.join("agy.cmd");
            fs::write(&path, "@ECHO off\r\n").expect("write cmd");
            path
        };

        #[cfg(not(windows))]
        let bin_path = {
            let path = local_bin.join("agy");
            fs::write(&path, "#!/bin/sh\necho 1.0.0\n").expect("write script");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;

                let mut perms = fs::metadata(&path).expect("metadata").permissions();
                perms.set_mode(0o755);

                fs::set_permissions(&path, perms).expect("chmod");
            }

            path
        };

        let mut env_map = BTreeMap::new();
        env_map.insert(
            "HOME".to_string(),
            temp.path().to_string_lossy().into_owned(),
        );
        assert_eq!(
            LoginShellEnv::resolve_executable("~/.local/bin/agy", &env_map),
            Some(bin_path)
        );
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

    #[test]
    fn login_shell_env_resolves_executables_and_windows_cmd_shims() {
        use tempfile::TempDir;

        let temp = TempDir::new().expect("temp dir");
        let bin_dir = temp.path().join("bin");
        let pkg_dir = bin_dir.join("node_modules").join("demo");
        fs::create_dir_all(&pkg_dir).expect("create dirs");
        let script = pkg_dir.join("cli.js");
        let shim = bin_dir.join("demo.cmd");
        fs::write(&script, "console.log('ok');").expect("write script");

        fs::write(
            &shim,
            "@ECHO off\r\n\"%~dp0\\node.exe\" \"%dp0%\\node_modules\\demo\\cli.js\" %*\r\n",
        )
        .expect("write cmd shim");

        let unwrapped = LoginShellEnv::unwrap_windows_npm_shim(&shim).expect("unwrap cmd shim");
        assert_eq!(unwrapped.1, script);
        let env_map = LoginShellEnv::resolve();
        assert!(!env_map.is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn extra_fallback_path_provider_uses_login_home_with_user_priority_for_all_callers() {
        use std::slice;

        use tempfile::TempDir;

        struct ResetProviderGuard;

        impl Drop for ResetProviderGuard {
            fn drop(&mut self) {
                LoginShellEnv::set_extra_fallback_path_provider(None);
            }
        }

        let temp = TempDir::new().expect("temp dir");
        let injected_dir = temp.path().join("custom-harness-bin");
        let missing_dir = temp.path().join("missing-harness-bin");
        fs::create_dir_all(&injected_dir).expect("create extra dir");

        let candidates = unix_fallback_path_dirs_with_extra(
            Some(temp.path()),
            "macos",
            slice::from_ref(&injected_dir),
        );

        let injected_pos = candidates
            .iter()
            .position(|dir| dir == &injected_dir)
            .expect("injected dir present");
        let homebrew_pos = candidates
            .iter()
            .position(|dir| dir == Path::new("/opt/homebrew/bin"))
            .expect("homebrew dir present");
        assert!(injected_pos < homebrew_pos);

        let _reset = ResetProviderGuard;
        let existing_for_cb = injected_dir.clone();
        let missing_for_cb = missing_dir.clone();
        LoginShellEnv::set_extra_fallback_path_provider(Some(Arc::new(move |_home, _platform| {
            vec![existing_for_cb.clone(), missing_for_cb.clone()]
        })));

        let resolved = LoginShellEnv::resolve();
        let path_entries: Vec<PathBuf> = resolved
            .get("PATH")
            .map(|raw| env::split_paths(raw).collect())
            .unwrap_or_default();

        assert!(path_entries.contains(&injected_dir));
        assert!(!path_entries.contains(&missing_dir));
    }
}
