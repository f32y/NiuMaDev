//! Cross-platform client auto-update engine for NiuMaDev.
//!
//! - macOS delegates to the pinned Sparkle 2.9.6 framework with native AppKit dialogs and reads
//!   the legacy-compatible `SUFeedURL` (`/appcast.xml`) stamped into `Info.plist`.
//! - Windows and Linux poll the v3 JSON update feed (`/v3/{stable,nightly}.json`), enforce a
//!   strict download origin whitelist and SHA-256 verification, and perform atomic in-place
//!   replacement on writable installations.

pub use crate::client::{
    CheckOutcome, DownloadOutcome, UpdaterError, check_for_update, download_and_verify,
};
pub use crate::manifest::{
    AvailableUpdate, DEFAULT_DOWNLOAD_ORIGIN, DEFAULT_FEED_BASE_URL, FEED_URL_OVERRIDE_ENV,
    GITHUB_RELEASES_URL, MACOS_SPARKLE_APPCAST_URL, UpdateManifest, UpdateTargetAsset,
    current_target_key, feed_url_for_channel, is_newer_version, is_valid_sha256,
    resolve_feed_base_url, validate_download_url, validate_release_page_url,
};
pub use crate::self_update::{
    ReplaceFilesError, discard_previous, is_install_dir_writable, is_permission_denied,
    replace_files,
};
pub use crate::zip_install::{
    InstallError, WINDOWS_EXECUTABLE_NAME, WINDOWS_SHELL_EXTENSION_NAME, cleanup_updates_dir,
    install_zip_package, unpack_zip_safely,
};

pub mod client;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod manifest;
pub mod self_update;
#[cfg(windows)]
pub mod windows;
pub mod zip_install;

use std::env;
use std::path::{Path, PathBuf};

/// Command-line flag passed to the relaunched Windows executable so it waits for the previous
/// instance to exit before clearing `.nmt-previous` backups.
pub const AWAIT_EXIT_FLAG: &str = "--await-exit";

/// Parses `--await-exit <pid>` from an argument iterator.
pub fn parse_await_exit_pid<I, S>(args: I) -> Option<u32>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        if arg.as_ref() == AWAIT_EXIT_FLAG {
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

/// Waits for a predecessor Windows process passed via `--await-exit <pid>` before acquiring
/// single-instance locks or modifying update directories.
pub fn wait_for_startup_predecessor() {
    #[cfg(windows)]
    {
        if let Some(pid) = parse_await_exit_pid(env::args().skip(1)) {
            windows::wait_for_predecessor(pid);
        }
    }
}

/// Removes `.nmt-previous` backup files from the installation directory and clears completed
/// update archives under `<data_dir>/updates`.
pub fn cleanup_startup_update(data_dir: Option<&Path>) {
    if let Some(install_dir) = current_install_dir() {
        discard_previous(&install_dir);
    }

    if let Some(dir) = data_dir {
        cleanup_updates_dir(&dir.join("updates"));
    }
}

/// Runs startup update settlement before opening any desktop windows.
///
/// On Windows, waits for a predecessor PID passed via `--await-exit`, removes `.nmt-previous`
/// backup files from the installation directory, and clears completed update archives under
/// `<data_dir>/updates`.
pub fn settle_startup_update(data_dir: Option<&Path>) {
    wait_for_startup_predecessor();
    cleanup_startup_update(data_dir);
}

#[cfg(test)]
mod tests {
    use super::{AWAIT_EXIT_FLAG, parse_await_exit_pid};

    #[test]
    fn parses_await_exit_pid_flag() {
        assert_eq!(
            parse_await_exit_pid(["NiuMaDev.exe", AWAIT_EXIT_FLAG, "4242"]),
            Some(4242)
        );
        assert_eq!(parse_await_exit_pid(["NiuMaDev.exe"]), None);
        assert_eq!(
            parse_await_exit_pid(["NiuMaDev.exe", AWAIT_EXIT_FLAG, "not-a-pid"]),
            None
        );
    }
}
