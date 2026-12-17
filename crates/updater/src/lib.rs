//! Cross-platform client auto-update engine.
//!
//! - macOS delegates to the pinned Sparkle 2.9.6 framework with native AppKit dialogs and reads
//!   the legacy-compatible `SUFeedURL` (`/appcast.xml`) stamped into `Info.plist`.
//! - Windows and Linux poll the v3 JSON update feed (`/v3/{stable,nightly}.json`), enforce a
//!   strict download origin allowlist and SHA-256 verification, and perform atomic in-place
//!   replacement on writable installations.

pub use crate::client::{
    CheckOutcome, DownloadOutcome, UpdateDownloadProgress, UpdaterError, check_for_update,
    download_and_verify,
};
pub use crate::manifest::{
    AvailableUpdate, UpdateManifest, UpdatePolicy, UpdateReleaseInfo, UpdateTargetAsset,
    current_target_key, feed_url_for_channel, is_newer_version, is_valid_sha256,
    resolve_feed_base_url, validate_download_url, validate_release_page_url,
};
pub use crate::self_update::{
    InstallError, ReplaceFilesError, cleanup_updates_dir, discard_previous,
    is_install_dir_writable, is_permission_denied, replace_files,
};
#[cfg(windows)]
pub use crate::zip_install::{WindowsPackageLayout, install_zip_package, unpack_zip_safely};

pub mod client;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod manifest;
pub mod self_update;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub mod zip_install;

use std::env;
use std::path::{Path, PathBuf};

/// Parses `<await_exit_flag> <pid>` from an argument iterator.
pub fn parse_await_exit_pid<I, S>(args: I, await_exit_flag: &str) -> Option<u32>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        if arg.as_ref() == await_exit_flag {
            return iter
                .next()
                .and_then(|value| value.as_ref().parse::<u32>().ok());
        }
    }

    None
}

/// Resolves the directory containing the currently running executable.
pub fn current_install_dir() -> Option<PathBuf> {
    env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// Waits for a predecessor Windows process passed via `<await_exit_flag> <pid>` before acquiring
/// single-instance locks or modifying update directories.
pub fn wait_for_startup_predecessor<I, S>(args: I, await_exit_flag: &str)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    #[cfg(windows)]
    {
        if let Some(pid) = parse_await_exit_pid(args, await_exit_flag) {
            windows::wait_for_predecessor(pid);
        }
    }

    #[cfg(not(windows))]
    let _ = (args, await_exit_flag);
}

/// Removes `.nmd-previous` (and legacy `.nmt-previous`) backup files from the Windows installation directory and clears
/// completed update archives under `updates_dir` on non-macOS platforms.
pub fn cleanup_startup_update(updates_dir: Option<&Path>) {
    #[cfg(windows)]
    if let Some(install_dir) = current_install_dir() {
        discard_previous(&install_dir);
    }

    #[cfg(not(target_os = "macos"))]
    if let Some(dir) = updates_dir {
        cleanup_updates_dir(dir);
    }

    #[cfg(target_os = "macos")]
    let _ = updates_dir;
}

#[cfg(test)]
mod tests {
    use super::parse_await_exit_pid;

    #[test]
    fn parses_await_exit_pid_flag() {
        assert_eq!(
            parse_await_exit_pid(["DemoApp.exe", "--await-exit", "4242"], "--await-exit"),
            Some(4242)
        );
        assert_eq!(parse_await_exit_pid(["DemoApp.exe"], "--await-exit"), None);
        assert_eq!(
            parse_await_exit_pid(["DemoApp.exe", "--await-exit", "not-a-pid"], "--await-exit"),
            None
        );
    }
}
