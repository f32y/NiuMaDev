#!/usr/bin/env python3
"""Build and optimize the nmd_web_core WebAssembly package into web/src/wasm."""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path


def run_checked(cmd: list[str]) -> None:
    resolved = shutil.which(cmd[0]) or cmd[0]
    proc = subprocess.run([resolved, *cmd[1:]], check=False)
    if proc.returncode != 0:
        raise SystemExit(proc.returncode)


def format_size(num_bytes: int) -> str:
    units = ("B", "KiB", "MiB", "GiB")
    value = float(num_bytes)
    for unit in units:
        if value < 1024.0 or unit == units[-1]:
            return f"{int(value)} B" if unit == "B" else f"{value:.2f} {unit}"
        value /= 1024.0
    return f"{num_bytes} B"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.parse_args()

    root_dir = Path(__file__).resolve().parent.parent
    out_dir = root_dir / "web" / "src" / "wasm"
    target_dir = Path(os.environ["CARGO_TARGET_DIR"]) if os.environ.get("CARGO_TARGET_DIR") else root_dir / "target"
    wasm_input = target_dir / "wasm32-unknown-unknown" / "wasm-release" / "nmd_web_core.wasm"

    run_checked(
        [
            "cargo",
            "build",
            # Keep WASM isolated from desktop workspace features to avoid extra crates and bloat.
            "--config",
            'resolver.feature-unification="selected"',
            "--manifest-path",
            str(root_dir / "Cargo.toml"),
            "-p",
            "nmd_web_core",
            "--target",
            "wasm32-unknown-unknown",
            "--profile",
            "wasm-release",
        ]
    )

    out_dir.mkdir(parents=True, exist_ok=True)
    for old_file in out_dir.glob("nmd_web_core*"):
        if old_file.is_file():
            old_file.unlink()

    run_checked(
        [
            "wasm-bindgen",
            "--target",
            "web",
            "--remove-name-section",
            "--remove-producers-section",
            "--out-dir",
            str(out_dir),
            "--out-name",
            "nmd_web_core",
            str(wasm_input),
        ]
    )

    out_wasm = out_dir / "nmd_web_core_bg.wasm"
    if shutil.which("wasm-opt"):
        run_checked(
            [
                "wasm-opt",
                "-Oz",
                "--enable-bulk-memory",
                "--enable-nontrapping-float-to-int",
                str(out_wasm),
                "-o",
                str(out_wasm),
            ]
        )

    size = out_wasm.stat().st_size
    print(f"{out_wasm.name}: {format_size(size)} ({size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
