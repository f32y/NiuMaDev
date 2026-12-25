#!/usr/bin/env python3
"""Cross-check Windows crates from macOS or Linux without MSVC/C toolchains.

`cargo check` and `cargo clippy` only need Rust metadata and pregenerated FFI
bindings without linking final binaries. On non-Windows hosts this script sets
`DOCS_RS=1` and `LIBSQLITE3_SYS_USE_PKG_CONFIG=1`, injects Cargo build-script
overrides discovered from `cargo metadata`, and supplies a no-op windres stub
for `embed-resource` (used by `gpui/build.rs`) so native MSVC, llvm-rc, Zig,
SQLite, mimalloc, and AWS-LC toolchains are not required for type-checking.
"""

from __future__ import annotations

import os
from collections.abc import Sequence
from pathlib import Path

from cross_check_common import APP_PACKAGE, CrossCheckSpec, run_cli, run_cross_check

DEFAULT_TARGET = "x86_64-pc-windows-msvc"
SHELL_EXTENSION_PACKAGE = "nmd_shell_extension"
ROOT_TRIGGER_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        "scripts/cross_check_common.py",
        "scripts/check-windows.py",
    }
)

WINDRES_STUB_SCRIPT = """#!/bin/sh
for arg in "$@"; do
    if [ "$arg" = "-V" ] || [ "$arg" = "/?" ]; then
        printf 'GNU windres (check-windows stub)\\n'
        exit 0
    fi
done
out=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output|-o)
            shift
            out="$1"
            ;;
        --output=*)
            out="${1#--output=}"
            ;;
    esac
    shift
done
if [ -n "$out" ]; then
    : > "$out"
fi
exit 0
"""


def ensure_windres_stub(target_dir: str) -> Path:
    """Create a cached no-op windres script inside the isolated target dir."""
    stub_dir = Path(target_dir)
    stub_dir.mkdir(parents=True, exist_ok=True)
    stub_path = stub_dir / "rc-stub.sh"

    if stub_path.is_file():
        try:
            existing = stub_path.read_text(encoding="utf-8")
        except OSError:
            existing = None
        if existing == WINDRES_STUB_SCRIPT and os.access(stub_path, os.X_OK):
            return stub_path

    # Atomic replace avoids ETXTBSY if another process inspects the stub concurrently.
    tmp_path = stub_dir / f".rc-stub.{os.getpid()}.tmp"
    tmp_path.write_text(WINDRES_STUB_SCRIPT, encoding="utf-8")
    tmp_path.chmod(0o755)
    os.replace(tmp_path, stub_path)
    return stub_path


def windows_cross_env(target: str, target_dir: str) -> dict[str, str]:
    """Supply a windres stub so `embed-resource` skips llvm-rc and C preprocessing."""
    target_underscored = target.replace("-", "_")
    env_key = f"RC_{target_underscored}"
    # Respect caller-provided RC overrides because custom cross-compilers may be configured.
    if any(os.environ.get(key) for key in (f"RC_{target}", env_key, "RC")):
        return {}

    # Emulating GNU windres avoids embed-resource's llvm-rc branch, which runs cc::Build
    # to preprocess .rc files and fails on hosts without clang-cl or MSVC cl.exe.
    stub_path = ensure_windres_stub(target_dir)
    return {env_key: str(stub_path)}


SPEC = CrossCheckSpec(
    program_name="check-windows",
    platform_label="Windows",
    native_sys_platform="win32",
    default_target=DEFAULT_TARGET,
    app_package=APP_PACKAGE,
    extra_root_packages=(SHELL_EXTENSION_PACKAGE,),
    target_dir_env_var="NMD_WINDOWS_CHECK_TARGET_DIR",
    target_dir_subdir="windows-check",
    root_trigger_files=ROOT_TRIGGER_FILES,
    extra_env_fn=windows_cross_env,
)


def main(argv: Sequence[str] | None = None) -> int:
    return run_cross_check(SPEC, description=__doc__, argv=argv)


if __name__ == "__main__":
    run_cli(SPEC, __doc__)
