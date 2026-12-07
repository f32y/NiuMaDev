//! Platform linker configuration for desktop binaries and test executables.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        emit_framework_rpaths();
    }
}

/// Emit loader rpaths so `Sparkle.framework` (`@rpath/Sparkle.framework/Versions/B/Sparkle`)
/// resolves both inside a packaged `.app` (`Contents/Frameworks`) and directly out of `target/`
/// during local development and `cargo test`.
fn emit_framework_rpaths() {
    for path in ["@executable_path/../Frameworks", "@executable_path"] {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{path}");
    }
}
