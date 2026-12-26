#!/usr/bin/env python3
"""Package NiuMaDev for Windows as a portable .zip archive with SHA-256 and JSON metadata.

Builds NiuMaDev.exe and NmdShellExt.dll (unless --skip-build is passed),
compresses a flat zip archive ready for direct download and self-updates,
writes a sha256sum-compatible .sha256 sidecar, and writes a .meta.json file
consumed by the release feed publisher.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

WORKSPACE_VERSION_RE = re.compile(r'^version\s*=\s*"([^"]+)"', re.MULTILINE)


def die(message: str) -> None:
    sys.stderr.write(f"error: {message}\n")
    raise SystemExit(1)


def read_workspace_version(cargo_toml: Path) -> str:
    text = cargo_toml.read_text(encoding="utf-8")
    match = WORKSPACE_VERSION_RE.search(text)
    if not match:
        die(f"could not read workspace version from {cargo_toml}")
    return match.group(1)


def run_cargo(args: list[str], cwd: Path, env: dict[str, str]) -> None:
    print(f"Running: cargo {' '.join(args)}")
    cargo = shutil.which("cargo", path=env.get("PATH")) or "cargo"
    proc = subprocess.run([cargo, *args], cwd=cwd, env=env, check=False)
    if proc.returncode != 0:
        die(f"cargo build failed with exit code {proc.returncode}")


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        for chunk in iter(lambda: fh.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", default="", help="SemVer version to stamp (default: Cargo.toml)")
    parser.add_argument("--tag", default="", help="release tag used in archive names (default: v<version>)")
    parser.add_argument("--profile", default="release", help="Cargo build profile (default: release)")
    parser.add_argument("--arch", default="x86_64", help="target architecture label (default: x86_64)")
    parser.add_argument("--binary", default="", help="explicit path to NiuMaDev.exe")
    parser.add_argument("--out-dir", default="dist", help="output directory (default: dist)")
    parser.add_argument("--skip-build", action="store_true", help="skip cargo build steps")
    parser.add_argument("--locked", action="store_true", help="pass --locked to cargo build")
    parser.add_argument("--offline", action="store_true", help="pass --offline to cargo build")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    crate_version = read_workspace_version(repo_root / "Cargo.toml")

    raw_version = args.version.strip() or crate_version
    clean_version = raw_version.lstrip("v")
    tag = args.tag.strip() or f"v{clean_version}"

    target_root = (
        Path(os.environ["CARGO_TARGET_DIR"])
        if os.environ.get("CARGO_TARGET_DIR")
        else repo_root / "target"
    )

    if not args.skip_build:
        build_env = dict(os.environ)
        build_env["NIUMADEV_VERSION"] = clean_version

        profile_args: list[str] = []
        if args.profile == "release":
            profile_args.append("--release")
        elif args.profile != "debug":
            profile_args.extend(["--profile", args.profile])
        if args.locked:
            profile_args.append("--locked")
        if args.offline:
            profile_args.append("--offline")

        run_cargo(
            [
                "build",
                # Keep Windows release packaging limited to the selected package feature graph.
                "--config",
                'resolver.feature-unification="selected"',
                "-p",
                "nmd_app",
                "-p",
                "nmd_shell_extension",
                *profile_args,
            ],
            repo_root,
            build_env,
        )

    binary = Path(args.binary) if args.binary.strip() else target_root / args.profile / "NiuMaDev.exe"
    if not binary.is_absolute():
        binary = repo_root / binary
    if not binary.is_file():
        die(f"executable not found at {binary}")

    package_name = f"NiuMaDev-windows-{args.arch}-{tag}"
    out_path = Path(args.out_dir)
    if not out_path.is_absolute():
        out_path = repo_root / out_path
    out_path.mkdir(parents=True, exist_ok=True)

    zip_path = out_path / f"{package_name}.zip"
    sha_path = out_path / f"{package_name}.zip.sha256"
    meta_path = out_path / f"{package_name}.meta.json"

    binary_dir = binary.parent
    shell_ext_name = "NmdShellExt.dll"
    built_shell_ext = binary_dir / shell_ext_name
    profile_shell_ext = target_root / args.profile / shell_ext_name
    source_shell_ext = built_shell_ext if built_shell_ext.is_file() else profile_shell_ext
    if not source_shell_ext.is_file():
        die(f"required Windows shell extension DLL not found: {shell_ext_name}")

    runtime_sources: list[tuple[str, Path]] = []
    for asset_name in ("conpty.dll", "OpenConsole.exe"):
        built_asset = binary_dir / asset_name
        repo_asset = repo_root / "assets" / "windows" / asset_name
        source_asset = built_asset if built_asset.is_file() else repo_asset
        if not source_asset.is_file():
            die(f"required Windows ConPTY runtime asset not found: {asset_name}")
        runtime_sources.append((asset_name, source_asset))

    if zip_path.exists():
        zip_path.unlink()

    files_to_pack: list[tuple[str, Path]] = [
        ("NiuMaDev.exe", binary),
        (shell_ext_name, source_shell_ext),
        *runtime_sources,
    ]
    third_party_licenses = repo_root / "THIRD_PARTY_LICENSES.md"
    if third_party_licenses.is_file():
        files_to_pack.append(("THIRD_PARTY_LICENSES.md", third_party_licenses))
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for arcname, src in files_to_pack:
            zf.write(src, arcname=arcname)

    digest = sha256_file(zip_path)
    size = zip_path.stat().st_size

    # Write LF line endings so sha256sum -c on Linux runners parses cleanly.
    sha_path.write_bytes(f"{digest}  {package_name}.zip\n".encode("ascii"))

    meta = {
        "target": f"windows-{args.arch}",
        "version": clean_version,
        "tag": tag,
        "asset": f"{package_name}.zip",
        "sha256": digest,
        "size": size,
    }
    meta_path.write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8", newline="\n")

    print(f"Packaged: {zip_path} ({size} bytes, sha256={digest})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
