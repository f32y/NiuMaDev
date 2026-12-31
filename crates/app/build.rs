//! Platform build metadata, Windows icon/version resources, and macOS Sparkle rpaths.

use std::env;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::path::PathBuf;

#[cfg(windows)]
use embed_resource::{NONE, compile};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=NIUMADEV_VERSION");
    let app_version = resolve_app_version();
    println!("cargo:rustc-env=NMD_APP_VERSION={app_version}");

    #[cfg(windows)]
    if env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_windows_resources(&app_version);
        if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            println!("cargo:rustc-link-arg-bins=/STACK:8388608");
        }
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        emit_framework_rpaths();

        if env::var("PROFILE").as_deref() == Ok("release") {
            // Standalone GUI executables have no plugins loading symbols from them;
            // omitting the Mach-O export trie avoids multi-MB dyld export metadata
            // and allows ld's dead-strip pass to reclaim unreferenced global symbols.
            println!("cargo:rustc-link-arg-bins=-Wl,-no_exported_symbols");
        }
    }
}

fn resolve_app_version() -> String {
    let from_env = env::var("NIUMADEV_VERSION")
        .ok()
        .map(|raw| raw.trim().trim_start_matches('v').to_string())
        .filter(|raw| !raw.is_empty());
    from_env.unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into()))
}

#[cfg(windows)]
fn embed_windows_resources(app_version: &str) {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_path = manifest_dir.join("../../assets/windows/app.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("niumadev.rc");
    let escaped_icon = icon_path.to_string_lossy().replace('\\', "\\\\");
    let escaped_version = app_version.replace('"', "\"\"");

    let (major, minor, patch) = parse_numeric_triple(app_version);

    let rc_content = format!(
        r#"1 ICON "{escaped_icon}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "NiuMaDev\0"
            VALUE "ProductName", "NiuMaDev\0"
            VALUE "InternalName", "NiuMaDev\0"
            VALUE "OriginalFilename", "NiuMaDev.exe\0"
            VALUE "FileVersion", "{escaped_version}\0"
            VALUE "ProductVersion", "{escaped_version}\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    );
    fs::write(&rc_path, rc_content).expect("write generated Windows resource script");
    compile(&rc_path, NONE)
        .manifest_required()
        .expect("compile Windows icon and version resources");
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

/// Emit loader rpaths so `Sparkle.framework` (`@rpath/Sparkle.framework/Versions/B/Sparkle`)
/// resolves both inside a packaged `.app` (`Contents/Frameworks`) and directly out of `target/`
/// during local development and `cargo test`.
fn emit_framework_rpaths() {
    for path in ["@executable_path/../Frameworks", "@executable_path"] {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{path}");
    }
}
