use std::collections::BTreeMap;
#[cfg(windows)]
use std::io::Read;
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

#[cfg(all(test, windows))]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn env_with_path(dirs: &[&Path]) -> BTreeMap<String, String> {
        let joined = env::join_paths(dirs).expect("join PATH");

        let mut map = BTreeMap::new();

        map.insert("Path".to_string(), joined.to_string_lossy().into_owned());

        map
    }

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
