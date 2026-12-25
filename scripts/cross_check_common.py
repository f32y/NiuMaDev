"""Shared driver for cross-platform `cargo check` / `cargo clippy` scripts."""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from collections import deque
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

APP_PACKAGE = "nmd_app"
PRIVATE_SEED_SYMBOL = "EVP_PKEY_get_private_seed"


@dataclass(frozen=True)
class CrossCheckSpec:
    program_name: str
    platform_label: str
    native_sys_platform: str
    default_target: str
    target_dir_env_var: str
    target_dir_subdir: str
    root_trigger_files: frozenset[str]
    app_package: str = APP_PACKAGE
    extra_root_packages: tuple[str, ...] = ()
    extra_env_fn: Callable[[str, str], dict[str, str]] | None = None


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


def collect_reachable_workspace_packages(
    metadata: dict[str, Any],
    root_package: str,
) -> tuple[str, dict[str, tuple[str, str]]]:
    """Return `(workspace_root, {pkg_id: (pkg_name, pkg_dir)})` for `root_package`'s graph."""
    root = normalize_path(metadata["workspace_root"]).rstrip("/")
    member_ids = set(metadata["workspace_members"])
    packages_by_id: dict[str, dict[str, Any]] = {
        pkg["id"]: pkg for pkg in metadata["packages"]
    }

    root_id = next(
        (
            pkg_id
            for pkg_id in member_ids
            if packages_by_id.get(pkg_id, {}).get("name") == root_package
        ),
        None,
    )
    if root_id is None:
        raise RuntimeError(f"workspace package `{root_package}` not found in metadata")

    nodes_by_id: dict[str, list[str]] = {
        node["id"]: list(node.get("dependencies", ()))
        for node in metadata.get("resolve", {}).get("nodes", ())
    }

    reachable: set[str] = set()
    queue: deque[str] = deque([root_id])
    while queue:
        current = queue.popleft()
        if current in reachable:
            continue
        reachable.add(current)
        for dep_id in nodes_by_id.get(current, ()):
            if dep_id not in reachable:
                queue.append(dep_id)

    members: dict[str, tuple[str, str]] = {}
    for pkg_id in reachable & member_ids:
        pkg = packages_by_id[pkg_id]
        manifest = normalize_path(pkg["manifest_path"])
        directory = re.sub(r"/Cargo\.toml$", "", manifest)
        members[pkg_id] = (pkg["name"], directory)

    return root, members


def plan_staged_invocations(
    spec: CrossCheckSpec,
    metadata: dict[str, Any],
    staged_files: Sequence[str],
) -> list[tuple[list[str], list[str]]]:
    """Return Cargo `(packages, target_selection)` pairs to check for staged files."""
    workspace_root, app_members = collect_reachable_workspace_packages(
        metadata, spec.app_package
    )
    app_member_names = {name for name, _ in app_members.values()}

    all_members: dict[str, tuple[str, str]] = dict(app_members)
    extra_member_names: dict[str, set[str]] = {}
    for extra_root in spec.extra_root_packages:
        _, members = collect_reachable_workspace_packages(metadata, extra_root)
        all_members.update(members)
        extra_member_names[extra_root] = {name for name, _ in members.values()}

    member_dirs = list(all_members.values())

    changed_pkgs: set[str] = set()
    root_triggered = False

    for rel_path in staged_files:
        if rel_path in spec.root_trigger_files:
            root_triggered = True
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

    if not changed_pkgs and not root_triggered:
        return []

    all_targets_pkgs = set(changed_pkgs)
    for extra_root, names in extra_member_names.items():
        if root_triggered or bool(changed_pkgs & names):
            all_targets_pkgs.add(extra_root)

    app_graph_touched = root_triggered or bool(changed_pkgs & app_member_names)
    invocations: list[tuple[list[str], list[str]]] = []

    if all_targets_pkgs:
        invocations.append((sorted(all_targets_pkgs), ["--all-targets"]))
    if app_graph_touched and spec.app_package not in all_targets_pkgs:
        invocations.append(([spec.app_package], ["--bins"]))

    return invocations


def toml_string(value: str) -> str:
    return json.dumps(value)


def toml_string_list(values: Sequence[str]) -> str:
    return "[" + ",".join(toml_string(item) for item in values) + "]"


def discover_build_script_overrides(
    metadata: dict[str, Any],
    target: str,
) -> list[str]:
    """Build `--config` overrides skipping C/CMake build scripts on cross hosts."""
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


def resolve_target_dir(
    repo_root: Path,
    spec: CrossCheckSpec,
    cli_target_dir: str | None,
) -> str:
    if cli_target_dir:
        return cli_target_dir
    if os.environ.get(spec.target_dir_env_var):
        return os.environ[spec.target_dir_env_var]
    base_target = os.environ.get("CARGO_TARGET_DIR") or str(repo_root / "target")
    return os.path.join(base_target, spec.target_dir_subdir)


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
    extra_env: dict[str, str] | None = None,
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
        if extra_env:
            env.update(extra_env)

    proc = subprocess.run(cmd, cwd=repo_root, env=env, check=False)
    return proc.returncode


def build_parser(spec: CrossCheckSpec, description: str | None) -> argparse.ArgumentParser:
    default_pkgs = ", ".join((spec.app_package, *spec.extra_root_packages))
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument(
        "--target",
        default=spec.default_target,
        help=f"{spec.platform_label} Rust target triple (default: {spec.default_target})",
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
        help=f"workspace package to check (repeatable; default: {default_pkgs})",
    )
    parser.add_argument(
        "--all-targets",
        action="store_true",
        help="check library, binaries, tests, and examples",
    )
    parser.add_argument(
        "--staged",
        action="store_true",
        help=f"check only staged crates in the {spec.platform_label} dependency graph",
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
        help=(
            "override isolated Cargo target directory "
            f"(default: <target>/{spec.target_dir_subdir})"
        ),
    )
    parser.add_argument(
        "extra_args",
        nargs=argparse.REMAINDER,
        help="additional arguments forwarded to cargo (prefix with `--`)",
    )
    return parser


def run_cross_check(
    spec: CrossCheckSpec,
    *,
    description: str | None,
    argv: Sequence[str] | None = None,
) -> int:
    configure_stdio()
    parser = build_parser(spec, description)
    args = parser.parse_args(argv)

    repo_root = Path(__file__).resolve().parent.parent
    cross_host = sys.platform != spec.native_sys_platform

    if args.staged and not cross_host:
        return 0

    staged_files: list[str] = []
    if args.staged:
        staged_files = git_staged_files(repo_root)
        has_relevant_file = any(
            path in spec.root_trigger_files
            or path.endswith(".rs")
            or path.endswith("/Cargo.toml")
            for path in staged_files
        )
        if not has_relevant_file:
            return 0

    metadata = load_metadata(repo_root, args.target)

    invocations: list[tuple[list[str], list[str]]] = []
    if args.staged:
        invocations = plan_staged_invocations(spec, metadata, staged_files)
        if not invocations:
            return 0
    else:
        packages = args.packages or [spec.app_package, *spec.extra_root_packages]
        target_selection = ["--all-targets"] if args.all_targets else []
        invocations.append((packages, target_selection))

    std_flags = resolve_std_flags(repo_root, args.target) if cross_host else []
    overrides = (
        discover_build_script_overrides(metadata, args.target) if cross_host else []
    )
    target_dir = resolve_target_dir(repo_root, spec, args.target_dir)
    extra_env = (
        spec.extra_env_fn(args.target, target_dir)
        if cross_host and spec.extra_env_fn is not None
        else None
    )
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
            extra_env=extra_env,
        )
        if status != 0:
            return status

    return 0


def run_cli(spec: CrossCheckSpec, description: str | None) -> None:
    try:
        raise SystemExit(run_cross_check(spec, description=description))
    except RuntimeError as exc:
        sys.stderr.write(f"{spec.program_name}: {exc}\n")
        raise SystemExit(1)
