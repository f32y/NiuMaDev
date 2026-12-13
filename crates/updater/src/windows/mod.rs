//! Windows zip self-update installation and relaunch helpers.

pub mod file_version;

mod process_exit;

use std::path::Path;
use std::process::{self, Command};
use std::time::Duration;

use tracing::warn;

use crate::zip_install::{InstallError, WindowsPackageLayout, install_zip_package};

const PREDECESSOR_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits briefly for the predecessor process to terminate after an in-place update relaunch.
pub fn wait_for_predecessor(pid: u32) {
    if !process_exit::wait_for_exit(pid, PREDECESSOR_EXIT_TIMEOUT) {
        warn!(pid, "predecessor process did not exit before timeout");
    }
}

/// Unpacks `zip_path`, atomically swaps files inside `install_dir`, and relaunches the updated
/// executable with `<await_exit_flag> <current_pid>`.
pub fn install_and_relaunch(
    zip_path: &Path,
    staging_dir: &Path,
    install_dir: &Path,
    layout: &WindowsPackageLayout,
    await_exit_flag: &str,
) -> Result<(), InstallError> {
    install_zip_package(zip_path, staging_dir, install_dir, layout)?;

    let exe_path = install_dir.join(layout.executable_name);
    let pid = process::id().to_string();

    Command::new(&exe_path)
        .args([await_exit_flag, &pid])
        .current_dir(install_dir)
        .spawn()
        .map_err(|err| InstallError::Relaunch(err.to_string()))?;

    Ok(())
}
