#!/usr/bin/env python3
"""Cross-check macOS crates from Windows or Linux without Xcode/C toolchains.

`cargo check` and `cargo clippy` only need Rust metadata and pregenerated FFI
bindings without linking final binaries. On non-macOS hosts this script sets
`DOCS_RS=1` and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1` and injects Cargo
build-script overrides discovered dynamically from `cargo metadata` so native
Metal, Objective-C, Zig, SQLite, mimalloc, AWS-LC, and Sparkle build scripts do
not block type-checking.
"""

from __future__ import annotations

from collections.abc import Sequence

from cross_check_common import APP_PACKAGE, CrossCheckSpec, run_cli, run_cross_check

DEFAULT_TARGET = "aarch64-apple-darwin"
ROOT_TRIGGER_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        "scripts/cross_check_common.py",
        "scripts/check-macos.py",
    }
)

SPEC = CrossCheckSpec(
    program_name="check-macos",
    platform_label="macOS",
    native_sys_platform="darwin",
    default_target=DEFAULT_TARGET,
    app_package=APP_PACKAGE,
    target_dir_env_var="NMD_MACOS_CHECK_TARGET_DIR",
    target_dir_subdir="macos-check",
    root_trigger_files=ROOT_TRIGGER_FILES,
)


def main(argv: Sequence[str] | None = None) -> int:
    return run_cross_check(SPEC, description=__doc__, argv=argv)


if __name__ == "__main__":
    run_cli(SPEC, __doc__)
