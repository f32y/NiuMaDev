use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use std::{env, fs, str};

use parking_lot::Mutex;

const CACHE_TTL: Duration = Duration::from_secs(300);

struct CachedEnv {
    platform: &'static str,
    captured_at: Instant,
    values: BTreeMap<String, String>,
}

static LOGIN_ENV_CACHE: Mutex<Option<CachedEnv>> = Mutex::new(None);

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
        {
            let guard = LOGIN_ENV_CACHE.lock();

            if let Some(cached) = guard.as_ref()
                && cached.platform == platform
                && cached.captured_at.elapsed() < CACHE_TTL
            {
                return cached.values.clone();
            }
        }

        let mut merged: BTreeMap<String, String> = env::vars().collect();

        if platform != "windows"
            && let Some(shell_vars) = capture_unix_login_shell_env()
        {
            for (key, value) in shell_vars {
                merged.insert(key, value);
            }
        }

        let mut guard = LOGIN_ENV_CACHE.lock();

        *guard = Some(CachedEnv {
            platform,
            captured_at: Instant::now(),
            values: merged.clone(),
        });

        merged
    }

    /// Clears the cached login-shell environment snapshot.
    pub fn invalidate() {
        *LOGIN_ENV_CACHE.lock() = None;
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
            return is_executable_file(candidate).then(|| candidate.to_path_buf());
        }

        let path_value = env_map
            .get("PATH")
            .or_else(|| env_map.get("Path"))
            .map(String::as_str)?;

        for dir in env::split_paths(path_value) {
            let full = dir.join(trimmed);

            if is_executable_file(&full) {
                return Some(full);
            }

            if cfg!(windows) {
                for ext in [".exe", ".cmd", ".bat"] {
                    let with_ext = dir.join(format!("{trimmed}{ext}"));

                    if is_executable_file(&with_ext) {
                        return Some(with_ext);
                    }
                }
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

    let output = Command::new(&shell).args(["-lc", "env -0"]).output().ok()?;

    if !output.status.success() {
        return None;
    }

    let mut parsed = BTreeMap::new();

    for entry in output.stdout.split(|&byte| byte == 0) {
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

    Some(parsed)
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

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };

    if !meta.is_file() {
        return false;
    }

    #[cfg(unix)]
    {
        meta.permissions().mode() & 0o111 != 0
    }

    #[cfg(not(unix))]
    {
        true
    }
}
