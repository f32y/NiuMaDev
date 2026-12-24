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

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from collections import deque
from collections.abc import Sequence
from pathlib import Path
from typing import Any

DEFAULT_TARGET = "aarch64-apple-darwin"
APP_PACKAGE = "nmd_app"
PRIVATE_SEED_SYMBOL = "EVP_PKEY_get_private_seed"
ROOT_TRIGGER_FILES = frozenset(
    {
        "Cargo.toml",
        "Cargo.lock",
        ".cargo/config.toml",
        "scripts/check-macos.py",
    }
)


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def normalize_path(path: str) -> str:
    return path.replace("\\", "/")


def resolve_tool(name: str) -> str:
    return shutil.which(name) or name


def run_capture(cmd: Sequence[str], *, cwd: Path) -> subprocess.CompletedProcess[bytes]:
    resolved = [resolve_tool(cmd[0]), *cmd[1:]]
    return subprocess.run(
        resolved,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )


def git_staged_files(repo_root: Path) -> list[str]:
    proc = run_capture(
        ["git", "diff", "--cached", "--name-only", "-z", "--diff-filter=ACMRD"],
        cwd=repo_root,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(err or f"git diff exited with status {proc.returncode}")
    raw = proc.stdout.decode("utf-8", errors="replace")
    return [normalize_path(entry) for entry in raw.split("\0") if entry]


def load_metadata(repo_root: Path, target: str) -> dict[str, Any]:
    proc = run_capture(
        [
            "cargo",
            "metadata",
            "--format-version",
            "1",
            "--filter-platform",
            target,
        ],
        cwd=repo_root,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(err or f"cargo metadata exited with status {proc.returncode}")
    return json.loads(proc.stdout.decode("utf-8", errors="replace"))


def collect_desktop_workspace_packages(
    metadata: dict[str, Any],
) -> tuple[str, dict[str, tuple[str, str]]]:
    """Return `(workspace_root, {pkg_id: (pkg_name, pkg_dir)})` for `nmd_app`'s graph."""
    root = normalize_path(metadata["workspace_root"]).rstrip("/")
    member_ids = set(metadata["workspace_members"])
    packages_by_id: dict[str, dict[str, Any]] = {
        pkg["id"]: pkg for pkg in metadata["packages"]
    }

    app_id = next(
        (
            pkg_id
            for pkg_id in member_ids
            if packages_by_id.get(pkg_id, {}).get("name") == APP_PACKAGE
        ),
        None,
    )
    if app_id is None:
        raise RuntimeError(f"workspace package `{APP_PACKAGE}` not found in metadata")

    nodes_by_id: dict[str, list[str]] = {
        node["id"]: list(node.get("dependencies", ()))
        for node in metadata.get("resolve", {}).get("nodes", ())
    }

    reachable: set[str] = set()
    queue: deque[str] = deque([app_id])
    while queue:
        current = queue.popleft()
        if current in reachable:
            continue
        reachable.add(current)
        for dep_id in nodes_by_id.get(current, ()):
            if dep_id not in reachable:
                queue.append(dep_id)

    desktop_members: dict[str, tuple[str, str]] = {}
    for pkg_id in reachable & member_ids:
        pkg = packages_by_id[pkg_id]
        manifest = normalize_path(pkg["manifest_path"])
        directory = re.sub(r"/Cargo\.toml$", "", manifest)
        desktop_members[pkg_id] = (pkg["name"], directory)

    return root, desktop_members


def classify_staged_targets(
    repo_root: Path,
    metadata: dict[str, Any],
    staged_files: Sequence[str],
) -> tuple[list[str], bool]:
    """Return `(changed_desktop_pkgs, check_app_bin)` for staged files."""
    workspace_root, desktop_members = collect_desktop_workspace_packages(metadata)
    member_dirs = list(desktop_members.values())

    changed_pkgs: set[str] = set()
    check_app_bin = False

    for rel_path in staged_files:
        if rel_path in ROOT_TRIGGER_FILES:
            check_app_bin = True
            continue
        if not (rel_path.endswith(".rs") or rel_path.endswith("/Cargo.toml")):
            continue

        full_path = f"{workspace_root}/{rel_path}"
        candidates = [
            (name, directory)
            for name, directory in member_dirs
            if full_path == directory or full_path.startswith(f"{directory}/")
        ]
        if not candidates:
            continue
        pkg_name, _ = max(candidates, key=lambda item: len(item[1]))
        changed_pkgs.add(pkg_name)

    return sorted(changed_pkgs), check_app_bin


def toml_string(value: str) -> str:
    return json.dumps(value)


def toml_string_list(values: Sequence[str]) -> str:
    return "[" + ",".join(toml_string(item) for item in values) + "]"


def discover_build_script_overrides(
    metadata: dict[str, Any],
    target: str,
) -> list[str]:
    """Build `--config` overrides skipping C/CMake build scripts on non-macOS hosts."""
    target_cfg = target.replace("-", "_")
    overrides: list[str] = []
    seen_links: set[str] = set()

    for pkg in metadata.get("packages", ()):
        name = pkg.get("name")
        links = pkg.get("links")
        if not links or links in seen_links:
            continue

        if name == "libmimalloc-sys":
            seen_links.add(links)
            overrides.extend(
                (
                    "--config",
                    f"target.{target}.{links}.rustc-link-lib=[]",
                )
            )
            continue

        if name in ("aws-lc-sys", "aws-lc-fips-sys"):
            seen_links.add(links)
            manifest_dir = Path(pkg["manifest_path"]).parent
            src_dir = manifest_dir / "src"
            binding_cfg = target_cfg
            binding_file = src_dir / f"{target_cfg}_crypto.rs"
            if not binding_file.is_file():
                binding_cfg = "universal"
                binding_file = src_dir / "universal_crypto.rs"

            cfgs = [binding_cfg]
            if binding_file.is_file():
                contents = binding_file.read_text(encoding="utf-8", errors="replace")
                if PRIVATE_SEED_SYMBOL in contents:
                    cfgs.append("aws_lc_has_native_private_seed")

            overrides.extend(
                (
                    "--config",
                    f"target.{target}.{links}.rustc-cfg={toml_string_list(cfgs)}",
                    "--config",
                    f"target.{target}.{links}.include={toml_string('unused')}",
                )
            )

    return overrides


def resolve_std_flags(repo_root: Path, target: str) -> list[str]:
    """Use prebuilt `rust-std` when installed, or fall back to nightly `-Z build-std`."""
    sysroot_proc = run_capture(["rustc", "--print", "sysroot"], cwd=repo_root)
    if sysroot_proc.returncode != 0:
        err = sysroot_proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(err or "failed to query rustc sysroot")
    sysroot = Path(sysroot_proc.stdout.decode("utf-8", errors="replace").strip())

    target_lib_dir = sysroot / "lib" / "rustlib" / target / "lib"
    if target_lib_dir.is_dir():
        return []

    rust_src_dir = sysroot / "lib" / "rustlib" / "src" / "rust" / "library"
    version_proc = run_capture(["rustc", "--version"], cwd=repo_root)
    version_text = version_proc.stdout.decode("utf-8", errors="replace")
    if rust_src_dir.is_dir() and ("nightly" in version_text or "-dev" in version_text):
        return ["-Z", "build-std=std,panic_unwind"]

    raise RuntimeError(
        f"missing rust-std for {target}; install it once with:\n"
        f"  rustup target add {target}"
    )


def resolve_target_dir(repo_root: Path, cli_target_dir: str | None) -> str:
    if cli_target_dir:
        return cli_target_dir
    if os.environ.get("NMD_MACOS_CHECK_TARGET_DIR"):
        return os.environ["NMD_MACOS_CHECK_TARGET_DIR"]
    base_target = os.environ.get("CARGO_TARGET_DIR") or str(repo_root / "target")
    return os.path.join(base_target, "macos-check")


def run_cargo_invocation(
    *,
    repo_root: Path,
    subcommand: str,
    target: str,
    target_dir: str,
    std_flags: Sequence[str],
    overrides: Sequence[str],
    packages: Sequence[str],
    target_selection: Sequence[str],
    quiet: bool,
    offline: bool,
    message_format: str | None,
    extra_args: Sequence[str],
    cross_host: bool,
) -> int:
    cmd = [resolve_tool("cargo"), subcommand]
    cmd.extend(std_flags)
    cmd.extend(("--target", target))
    if subcommand == "clippy":
        cmd.append("--no-deps")
    if quiet:
        cmd.append("--quiet")
    if offline:
        cmd.append("--offline")
    if message_format:
        cmd.append(f"--message-format={message_format}")
    for pkg in packages:
        cmd.extend(("-p", pkg))
    cmd.extend(target_selection)
    cmd.extend(overrides)
    cmd.extend(extra_args)

    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = target_dir
    if cross_host:
        env["DOCS_RS"] = "1"
        env["LIBSQLITE3_SYS_USE_PKG_CONFIG"] = "1"

    proc = subprocess.run(cmd, cwd=repo_root, env=env, check=False)
    return proc.returncode


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--target",
        default=DEFAULT_TARGET,
        help=f"macOS Rust target triple (default: {DEFAULT_TARGET})",
    )
    parser.add_argument(
        "--clippy",
        action="store_true",
        help="run `cargo clippy` instead of `cargo check`",
    )
    parser.add_argument(
        "-p",
        "--package",
        action="append",
        dest="packages",
        default=[],
        help=f"workspace package to check (repeatable; default: {APP_PACKAGE})",
    )
    parser.add_argument(
        "--all-targets",
        action="store_true",
        help="check library, binaries, tests, and examples",
    )
    parser.add_argument(
        "--staged",
        action="store_true",
        help="check only staged crates in nmd_app's macOS dependency graph",
    )
    parser.add_argument(
        "--quiet",
        action="store_true",
        help="pass --quiet to cargo",
    )
    parser.add_argument(
        "--offline",
        action="store_true",
        help="pass --offline to cargo",
    )
    parser.add_argument(
        "--message-format",
        default=None,
        help="pass --message-format=<fmt> to cargo",
    )
    parser.add_argument(
        "--target-dir",
        default=None,
        help="override isolated Cargo target directory (default: <target>/macos-check)",
    )
    parser.add_argument(
        "extra_args",
        nargs=argparse.REMAINDER,
        help="additional arguments forwarded to cargo (prefix with `--`)",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    configure_stdio()
    parser = build_parser()
    args = parser.parse_args(argv)

    repo_root = Path(__file__).resolve().parent.parent
    cross_host = sys.platform != "darwin"

    if args.staged and not cross_host:
        return 0

    staged_files: list[str] = []
    if args.staged:
        staged_files = git_staged_files(repo_root)
        has_relevant_file = any(
            path in ROOT_TRIGGER_FILES
            or path.endswith(".rs")
            or path.endswith("/Cargo.toml")
            for path in staged_files
        )
        if not has_relevant_file:
            return 0

    metadata = load_metadata(repo_root, args.target)

    invocations: list[tuple[list[str], list[str]]] = []
    if args.staged:
        changed_pkgs, check_app_bin = classify_staged_targets(
            repo_root, metadata, staged_files
        )
        if not changed_pkgs and not check_app_bin:
            return 0
        if APP_PACKAGE in changed_pkgs:
            invocations.append((changed_pkgs, ["--all-targets"]))
        else:
            if changed_pkgs:
                invocations.append((changed_pkgs, ["--all-targets"]))
            invocations.append(([APP_PACKAGE], ["--bins"]))
    else:
        packages = args.packages or [APP_PACKAGE]
        target_selection = ["--all-targets"] if args.all_targets else []
        invocations.append((packages, target_selection))

    std_flags = resolve_std_flags(repo_root, args.target) if cross_host else []
    overrides = (
        discover_build_script_overrides(metadata, args.target) if cross_host else []
    )
    target_dir = resolve_target_dir(repo_root, args.target_dir)
    subcommand = "clippy" if args.clippy else "check"

    extra_args = list(args.extra_args)
    if extra_args and extra_args[0] == "--" and subcommand != "clippy":
        extra_args = extra_args[1:]

    for packages, target_selection in invocations:
        status = run_cargo_invocation(
            repo_root=repo_root,
            subcommand=subcommand,
            target=args.target,
            target_dir=target_dir,
            std_flags=std_flags,
            overrides=overrides,
            packages=packages,
            target_selection=target_selection,
            quiet=args.quiet,
            offline=args.offline,
            message_format=args.message_format,
            extra_args=extra_args,
            cross_host=cross_host,
        )
        if status != 0:
            return status

    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except RuntimeError as exc:
        sys.stderr.write(f"check-macos: {exc}\n")
        raise SystemExit(1)
