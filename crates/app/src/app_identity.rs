//! Single source of truth for NiuMaDev's OS, installer, keyring, IPC, and update coordinates,
//! injected downward into generic infrastructure crates (`nmd_platform`, `nmd_storage`,
//! `nmd_updater`).

use nmd_platform::ipc::SingleInstanceSpec;
use nmd_platform::notifications::NotificationIdentity;
use nmd_platform::secret_protect::KeyringIdentity;
#[cfg(windows)]
use nmd_platform::shell_integration::ShellIntegrationSpec;
use nmd_updater::UpdatePolicy;
#[cfg(windows)]
use nmd_updater::WindowsPackageLayout;

pub const APP_NAME: &str = "NiuMaDev";
pub const APP_VERSION: &str = env!("NMD_APP_VERSION");
pub const DEV_BUILD_VERSION: &str = "0.1.0";
pub const DEV_BUILD_LABEL: &str = "Dev Build";

pub fn is_dev_build_version(version: &str) -> bool {
    version.trim().trim_start_matches('v') == DEV_BUILD_VERSION
}

pub fn format_display_version(version: &str, with_v_prefix: bool) -> String {
    if is_dev_build_version(version) {
        DEV_BUILD_LABEL.to_string()
    } else if with_v_prefix {
        format!("v{version}")
    } else {
        version.to_string()
    }
}

#[cfg(windows)]
pub const WINDOWS_EXECUTABLE_NAME: &str = "NiuMaDev.exe";

#[cfg(windows)]
pub const WINDOWS_SHELL_EXTENSION_DLL: &str = "NmdShellExt.dll";

pub const AWAIT_EXIT_FLAG: &str = "--await-exit";
pub const GITHUB_RELEASES_URL: &str = "https://github.com/f32y/NiuMaDev/releases";

pub const GITHUB_THIRD_PARTY_LICENSES_URL: &str =
    "https://github.com/f32y/NiuMaDev/blob/main/THIRD_PARTY_LICENSES.md";

pub const APP_KEYRING_IDENTITY: KeyringIdentity = KeyringIdentity {
    macos_service: "io.f32.NiuMaDev.secret-key",
    linux_service: "niumadev",
    linux_label: "NiuMaDev Secret Key",
    account_prefix: "nmd",
};

pub const APP_NOTIFICATION_IDENTITY: NotificationIdentity = NotificationIdentity {
    app_id: APP_NAME,
    shortcut_file_name: "NiuMaDev.lnk",
};

pub const APP_SINGLE_INSTANCE_SPEC: SingleInstanceSpec = SingleInstanceSpec {
    mutex_name: r"Local\NiuMaDev.SingleInstance",
    pipe_name: r"\\.\pipe\NiuMaDev.Ipc",
};

pub const APP_TESTING_SINGLE_INSTANCE_SPEC: SingleInstanceSpec = SingleInstanceSpec {
    mutex_name: r"Local\NiuMaDev.Testing.SingleInstance",
    pipe_name: r"\\.\pipe\NiuMaDev.Testing.Ipc",
};

pub const fn single_instance_spec(testing: bool) -> SingleInstanceSpec {
    if testing {
        APP_TESTING_SINGLE_INSTANCE_SPEC
    } else {
        APP_SINGLE_INSTANCE_SPEC
    }
}

#[cfg(windows)]
pub const APP_SHELL_INTEGRATION_SPEC: ShellIntegrationSpec = ShellIntegrationSpec {
    dll_name: WINDOWS_SHELL_EXTENSION_DLL,
    clsid: "{f1d94feb-1aa5-4b27-9440-c3bc16247c61}",
    verb_id: "NiuMaDevOpen",
    verb_title: "Open in NiuMaDev",
    legacy_suffixes: &[
        r"Directory\shell\NiumaTermNewTab",
        r"Directory\Background\shell\NiumaTermNewTab",
        r"CLSID\{f240799c-a056-4f34-a6b0-926b9730ce3f}",
        r"Directory\shell\NiumaTermNewWindow",
        r"Directory\Background\shell\NiumaTermNewWindow",
    ],
};

pub const APP_UPDATE_POLICY: UpdatePolicy = UpdatePolicy {
    product_name: APP_NAME,
    default_feed_base_url: "https://nmd-updates.f32.io",
    default_download_origin: "https://nmd-downloads.f32.io",
    releases_page_url: GITHUB_RELEASES_URL,
    allowed_release_page_host: "github.com",
    allowed_release_page_path_prefix: "/f32y/niumadev/releases",
    feed_url_override_env: "NMD_UPDATE_FEED_URL",
    await_exit_flag: AWAIT_EXIT_FLAG,
};

#[cfg(windows)]
pub const APP_WINDOWS_PACKAGE_LAYOUT: WindowsPackageLayout = WindowsPackageLayout {
    executable_name: WINDOWS_EXECUTABLE_NAME,
    version_checked_companions: &[WINDOWS_SHELL_EXTENSION_DLL],
};

#[cfg(test)]
mod tests {
    use super::{
        APP_SINGLE_INSTANCE_SPEC, APP_TESTING_SINGLE_INSTANCE_SPEC, DEV_BUILD_LABEL,
        format_display_version, is_dev_build_version, single_instance_spec,
    };

    #[test]
    fn testing_mode_uses_isolated_single_instance_spec() {
        assert_eq!(single_instance_spec(false), APP_SINGLE_INSTANCE_SPEC);
        assert_eq!(single_instance_spec(true), APP_TESTING_SINGLE_INSTANCE_SPEC);
        assert_ne!(
            APP_SINGLE_INSTANCE_SPEC.mutex_name,
            APP_TESTING_SINGLE_INSTANCE_SPEC.mutex_name
        );
        assert_ne!(
            APP_SINGLE_INSTANCE_SPEC.pipe_name,
            APP_TESTING_SINGLE_INSTANCE_SPEC.pipe_name
        );
    }

    #[test]
    fn dev_build_version_displays_label_without_v_prefix() {
        assert!(is_dev_build_version("0.1.0"));
        assert!(is_dev_build_version("v0.1.0"));
        assert!(is_dev_build_version(" 0.1.0 "));
        assert!(!is_dev_build_version("3.8.410"));
        assert!(!is_dev_build_version("0.1.0-nightly.1"));

        assert_eq!(format_display_version("0.1.0", true), DEV_BUILD_LABEL);
        assert_eq!(format_display_version("0.1.0", false), DEV_BUILD_LABEL);
        assert_eq!(format_display_version("3.8.410", true), "v3.8.410");
        assert_eq!(format_display_version("3.8.410", false), "3.8.410");
    }
}
