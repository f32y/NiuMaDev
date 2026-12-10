//! Links the COM export definition file and embeds Windows DLL version resources.

#[cfg(windows)]
use std::env;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Command;

#[cfg(windows)]
use embed_resource::{NONE, compile};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!("cargo:rerun-if-changed=shell_extension.def");
    println!("cargo:rerun-if-changed=src/lib.rs");
    println!("cargo:rerun-if-changed=src/server.rs");
    println!("cargo:rerun-if-env-changed=NIUMADEV_VERSION");

    #[cfg(windows)]
    if env::var_os("CARGO_CFG_WINDOWS").is_some()
        && env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        configure_windows_dll();
    }
}

#[cfg(windows)]
fn configure_windows_dll() {
    let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let def_path = manifest_dir.join("shell_extension.def");

    println!("cargo:rustc-link-arg-cdylib=/DEF:{}", def_path.display());

    let app_version = resolve_app_version();
    let revision = resolve_crate_revision(&manifest_dir).unwrap_or_else(|| app_version.clone());

    embed_version_resource(&app_version, &revision);
}

#[cfg(windows)]
fn resolve_app_version() -> String {
    env::var("NIUMADEV_VERSION")
        .ok()
        .map(|raw| raw.trim().trim_start_matches('v').to_string())
        .filter(|raw| !raw.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into()))
}

#[cfg(windows)]
fn resolve_crate_revision(manifest_dir: &PathBuf) -> Option<String> {
    let output = Command::new("git")
        .args(["log", "-1", "--format=%h", "--abbrev=7", "--", "."])
        .current_dir(manifest_dir)
        .output()
        .ok()?;

    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(windows)]
fn embed_version_resource(app_version: &str, revision: &str) {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let rc_path = out_dir.join("nmd_shell_ext.rc");

    let escaped_version = app_version.replace('"', "\"\"");
    let escaped_revision = revision.replace('"', "\"\"");

    let (major, minor, patch) = parse_numeric_triple(
        &env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string()),
    );

    // Explorer keeps a registered shell extension DLL mapped in memory, so InternalVersion tracks
    // the crate revision separately from the app release version to avoid unnecessary swaps.
    let rc_content = format!(
        r#"1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 0x2
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "NiuMaDev Shell Extension\0"
            VALUE "ProductName", "NiuMaDev\0"
            VALUE "InternalName", "NiuMaDev Shell Extension\0"
            VALUE "OriginalFilename", "NmdShellExt.dll\0"
            VALUE "FileVersion", "{escaped_version}\0"
            VALUE "ProductVersion", "{escaped_version}\0"
            VALUE "InternalVersion", "{escaped_revision}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );

    fs::write(&rc_path, rc_content).expect("write generated Windows DLL resource script");

    compile(&rc_path, NONE)
        .manifest_required()
        .expect("compile Windows DLL version resources");
}

#[cfg(windows)]
fn parse_numeric_triple(version: &str) -> (u16, u16, u16) {
    let base = version
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()
        .unwrap_or("0.0.0");

    let mut parts = base.split('.').map(|part| part.parse::<u16>().unwrap_or(0));

    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}
