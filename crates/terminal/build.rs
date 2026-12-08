//! Copy bundled Windows Terminal ConPTY binaries (`conpty.dll` + `OpenConsole.exe`)
//! next to the built executable and into `OUT_DIR` for `cargo test`.

use std::path::PathBuf;
use std::{env, fs};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest: PathBuf = env::var("CARGO_MANIFEST_DIR").unwrap().into();

    let src_dir = manifest
        .join("..")
        .join("..")
        .join("assets")
        .join("windows");

    let out_dir: PathBuf = env::var("OUT_DIR").unwrap().into();

    let Some(profile_dir) = out_dir
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "build"))
        .and_then(|build_dir| build_dir.parent())
    else {
        println!("cargo:warning=could not derive target profile dir from OUT_DIR");

        return;
    };

    // Cargo propagates native search paths inside OUT_DIR to test processes.
    println!("cargo:rustc-link-search=native={}", out_dir.display());

    for name in ["conpty.dll", "OpenConsole.exe"] {
        let from = src_dir.join(name);

        println!("cargo:rerun-if-changed={}", from.display());

        for dir in [profile_dir, out_dir.as_path()] {
            let to = dir.join(name);

            if let Err(error) = fs::copy(&from, &to) {
                // A running app may lock the binary; warn without failing the build.
                println!(
                    "cargo:warning=failed to copy {} -> {}: {error}",
                    from.display(),
                    to.display()
                );
            }
        }
    }
}
