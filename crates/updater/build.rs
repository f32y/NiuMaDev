//! Obtain `Sparkle.framework` and place it where macOS builds resolve it at run time.
//!
//! The framework install name is `@rpath/Sparkle.framework/Versions/B/Sparkle`,
//! so the loader resolves it through the executable rpaths. A packaged `.app`
//! uses `@executable_path/../Frameworks`; a binary run directly out of `target/`
//! uses `@executable_path`, so a copy is placed beside the executables here as well.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

/// Pinned Sparkle release version matched against the release signing workflow.
const SPARKLE_VERSION: &str = "2.9.6";

const SPARKLE_SHA256: &str = "52bf9e88cdd972fc0c81501377a880e90d47031bd8ca5462488f843e2609e192";

/// Optional directory containing an existing `Sparkle.framework` for offline or CI reuse.
const FRAMEWORK_DIR_ENV: &str = "NMD_SPARKLE_FRAMEWORK_DIR";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed={FRAMEWORK_DIR_ENV}");
    println!("cargo:rerun-if-env-changed=DOCS_RS");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    // Non-macOS metadata checks set DOCS_RS because they lack `shasum`/`ditto`
    // and `cargo check` never links `Sparkle.framework`.
    if env::var_os("DOCS_RS").is_some() {
        return;
    }

    let out_dir: PathBuf = env::var("OUT_DIR").unwrap().into();

    let source = match env::var_os(FRAMEWORK_DIR_ENV) {
        Some(dir) => dir.into(),
        None => fetch_framework(&out_dir),
    };

    let framework = source.join("Sparkle.framework");

    assert!(
        framework.is_dir(),
        "no Sparkle.framework in {}",
        source.display()
    );

    let profile_dir = out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(|build_dir| build_dir.parent())
        .expect("OUT_DIR is not under a target profile directory")
        .to_path_buf();

    for dir in [profile_dir.clone(), profile_dir.join("deps")] {
        install(&framework, &dir);
    }

    println!(
        "cargo:rustc-link-search=framework={}",
        profile_dir.display()
    );

    println!("cargo:rustc-link-lib=framework=Sparkle");

    // This crate's test executables run out of deps/, where the second copy sits.
    println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path");
}

fn fetch_framework(out_dir: &Path) -> PathBuf {
    let unpacked = out_dir.join(format!("sparkle-{SPARKLE_VERSION}"));

    if unpacked.join("Sparkle.framework").is_dir() {
        return unpacked;
    }

    let archive = out_dir.join(format!("Sparkle-{SPARKLE_VERSION}.tar.xz"));

    if !archive.is_file() {
        let url = format!(
            "https://github.com/sparkle-project/Sparkle/releases/download/{SPARKLE_VERSION}/Sparkle-{SPARKLE_VERSION}.tar.xz"
        );

        let mut curl = Command::new("curl");

        curl.args(["-fsSL", "-o"]).arg(&archive).arg(&url);

        run(curl, "download Sparkle");
    }

    verify_checksum(&archive);

    fs::create_dir_all(&unpacked).expect("create the unpack directory");

    let mut tar = Command::new("tar");

    tar.arg("-xJf").arg(&archive).arg("-C").arg(&unpacked);

    run(tar, "unpack Sparkle");

    unpacked
}

fn verify_checksum(archive: &Path) {
    let output = Command::new("shasum")
        .args(["-a", "256"])
        .arg(archive)
        .output()
        .expect("run shasum");

    assert!(
        output.status.success(),
        "shasum failed on {}",
        archive.display()
    );

    let stdout = String::from_utf8(output.stdout).expect("shasum printed non-UTF-8");

    let digest = stdout
        .split_whitespace()
        .next()
        .expect("shasum printed no digest");

    if digest != SPARKLE_SHA256 {
        let _ = fs::remove_file(archive);

        panic!("Sparkle {SPARKLE_VERSION} archive is {digest}, expected {SPARKLE_SHA256}");
    }
}

/// Copy the framework with `ditto` so `Versions/Current` symlinks sealed by the
/// code signature stay intact.
fn install(framework: &Path, dir: &Path) {
    if let Err(err) = fs::create_dir_all(dir) {
        println!("cargo:warning=could not create {}: {err}", dir.display());

        return;
    }

    let destination = dir.join("Sparkle.framework");

    let mut ditto = Command::new("ditto");

    ditto.arg(framework).arg(&destination);

    match ditto.status() {
        Ok(status) if status.success() => {}
        Ok(status) => println!(
            "cargo:warning=ditto into {} exited with {status}",
            destination.display()
        ),
        Err(err) => println!(
            "cargo:warning=could not run ditto into {}: {err}",
            destination.display()
        ),
    }
}

fn run(mut command: Command, context: &str) {
    let status = command
        .status()
        .unwrap_or_else(|err| panic!("could not {context}: {err}"));

    assert!(
        status.success(),
        "could not {context}: exited with {status}"
    );
}
