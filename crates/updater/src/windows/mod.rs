//! Windows zip self-update installation and relaunch helpers.

pub mod file_version;

mod process_exit;

use std::path::Path;
use std::process::{self, Command};
use std::time::Duration;

use tracing::warn;

use crate::AWAIT_EXIT_FLAG;
use crate::zip_install::{InstallError, WINDOWS_EXECUTABLE_NAME, install_zip_package};

const PREDECESSOR_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits briefly for the predecessor process to terminate after an in-place update relaunch.
pub fn wait_for_predecessor(pid: u32) {
    if !process_exit::wait_for_exit(pid, PREDECESSOR_EXIT_TIMEOUT) {
        warn!(pid, "predecessor process did not exit before timeout");
    }
}

/// Unpacks `zip_path`, atomically swaps files inside `install_dir`, and relaunches the updated
/// executable with `--await-exit <current_pid>`.
pub fn install_and_relaunch(
    zip_path: &Path,
    staging_dir: &Path,
    install_dir: &Path,
) -> Result<(), InstallError> {
    install_zip_package(zip_path, staging_dir, install_dir)?;

    let exe_path = install_dir.join(WINDOWS_EXECUTABLE_NAME);
    let pid = process::id().to_string();

    Command::new(&exe_path)
        .args([AWAIT_EXIT_FLAG, &pid])
        .current_dir(install_dir)
        .spawn()
        .map_err(|err| InstallError::Relaunch(err.to_string()))?;

    Ok(())
}
