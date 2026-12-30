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
    WindowsPackageLayout, current_target_key, feed_url_for_channel, is_newer_version,
    is_valid_sha256, resolve_feed_base_url, validate_download_url, validate_release_page_url,
};
pub use crate::self_update::{
    InstallError, ReplaceFilesError, cleanup_updates_dir, discard_previous,
    is_install_dir_writable, is_permission_denied, replace_files,
};
#[cfg(windows)]
pub use crate::zip_install::{install_zip_package, unpack_zip_safely};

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

use nmd_protocol::state::UpdateChannel;

/// Cross-platform handle to a platform-managed native auto-updater (Sparkle on macOS; inert
/// placeholder on Windows/Linux where the built-in JSON updater runs).
pub struct NativeAutoUpdater {
    #[cfg(target_os = "macos")]
    inner: macos::Updater,
}

impl NativeAutoUpdater {
    /// Returns `true` when the active target delegates updates to a native updater engine.
    pub const fn is_supported() -> bool {
        cfg!(target_os = "macos")
    }

    /// Starts the native auto-updater when supported on this target.
    pub fn start(
        auto_check: bool,
        channel: UpdateChannel,
        testing: bool,
    ) -> Result<Option<Self>, String> {
        #[cfg(target_os = "macos")]
        {
            macos::Updater::start(auto_check, channel, testing)
                .map(|maybe| maybe.map(|inner| Self { inner }))
                .map_err(|err| err.to_string())
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = (auto_check, channel, testing);
            Ok(None)
        }
    }

    pub fn set_settings(&self, auto_check: bool, channel: UpdateChannel) {
        #[cfg(target_os = "macos")]
        self.inner.set_settings(auto_check, channel);
        #[cfg(not(target_os = "macos"))]
        let _ = (auto_check, channel);
    }

    pub fn check(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.check()
        }

        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    pub fn can_check(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.can_check()
        }

        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }
}

/// Checks whether the active installation target can be updated in place.
pub fn is_active_install_writable(install_dir: Option<&Path>, has_install_hook: bool) -> bool {
    if has_install_hook {
        return install_dir.is_some_and(is_install_dir_writable);
    }

    #[cfg(target_os = "linux")]
    {
        linux::current_appimage_path()
            .and_then(|path| path.parent().map(is_install_dir_writable))
            .unwrap_or(false)
    }

    #[cfg(not(target_os = "linux"))]
    {
        install_dir.is_some_and(is_install_dir_writable)
    }
}

/// Installs `archive_path` and relaunches the updated desktop executable for the active target.
pub fn install_and_relaunch(
    archive_path: &Path,
    staging_dir: &Path,
    install_dir: &Path,
    policy: &UpdatePolicy,
) -> Result<(), InstallError> {
    #[cfg(windows)]
    {
        windows::install_and_relaunch(
            archive_path,
            staging_dir,
            install_dir,
            &policy.windows_package,
            policy.await_exit_flag,
        )
    }

    #[cfg(target_os = "linux")]
    {
        let _ = (staging_dir, install_dir, policy);
        linux::install_and_relaunch(archive_path)
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (archive_path, staging_dir, policy);
        Err(InstallError::NotWritable {
            install_dir: install_dir.to_path_buf(),
        })
    }
}

/// Builds a synthetic release payload for tests (a zip archive containing the policy's Windows
/// executable on Windows, or raw `exe_bytes` elsewhere).
#[cfg(feature = "test-support")]
pub fn build_mock_update_archive(policy: &UpdatePolicy, exe_bytes: &[u8]) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::io::{Cursor, Write as _};

        use zip::ZipWriter;
        use zip::write::SimpleFileOptions;

        let mut cursor = Cursor::new(Vec::new());

        {
            let mut writer = ZipWriter::new(&mut cursor);

            writer
                .start_file(
                    policy.windows_package.executable_name,
                    SimpleFileOptions::default(),
                )
                .expect("start zip entry");

            writer.write_all(exe_bytes).expect("write exe bytes");
            writer.finish().expect("finish zip");
        }

        cursor.into_inner()
    }

    #[cfg(not(windows))]
    {
        let _ = policy;
        exe_bytes.to_vec()
    }
}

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
