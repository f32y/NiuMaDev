#!/usr/bin/env python3
"""Rebuild the checked-in libghostty-vt prebuilt static archive from source.

Supports both Windows (x86_64-pc-windows-msvc) and macOS
(aarch64-apple-darwin, x86_64-apple-darwin). Builds libghostty-vt-sys from the
pinned Ghostty sources via Zig in a scratch target directory, strips local
debug paths from the resulting static archive, updates
third_party/libghostty-vt-sys/prebuilt/<target>/, and (unless --skip-verify)
verifies linking with NMD_USE_PREBUILT_LIBGHOSTTY=1.
"""

from __future__ import annotations

import argparse
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

WINDOWS_TARGETS = {"x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc"}
MACOS_TARGETS = {
    "aarch64-apple-darwin": "arm64",
    "x86_64-apple-darwin": "x86_64",
}
OPTIMIZE_MODES = ("Debug", "ReleaseSafe", "ReleaseFast", "ReleaseSmall")


def die(message: str) -> None:
    sys.stderr.write(f"error: {message}\n")
    raise SystemExit(1)


def default_target() -> str:
    if sys.platform == "win32":
        return "x86_64-pc-windows-msvc"
    if sys.platform == "darwin":
        return "aarch64-apple-darwin"
    die(f"unsupported host platform {sys.platform!r}; run on Windows or macOS")
    return ""


def run_checked(
    cmd: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    capture_output: bool = False,
) -> subprocess.CompletedProcess[str]:
    resolved = shutil.which(cmd[0], path=env.get("PATH") if env else None) or cmd[0]
    proc = subprocess.run(
        [resolved, *cmd[1:]],
        cwd=cwd,
        env=env,
        check=False,
        capture_output=capture_output,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.returncode != 0:
        if capture_output and proc.stderr:
            sys.stderr.write(proc.stderr)
        die(f"{' '.join(cmd)} failed with exit code {proc.returncode}")
    return proc


def find_llvm_tool(name: str, env: dict[str, str]) -> str:
    override_key = name.upper().replace("-", "_")
    override = env.get(override_key)
    if override:
        path = Path(override).resolve()
        if not path.is_file():
            die(f"{override_key} does not exist: {path}")
        return str(path)

    on_path = shutil.which(name, path=env.get("PATH"))
    if on_path:
        return on_path

    for env_var in ("ProgramFiles", "ProgramFiles(x86)"):
        base_str = env.get(env_var)
        if not base_str:
            continue
        vs_root = Path(base_str) / "Microsoft Visual Studio"
        if not vs_root.is_dir():
            continue
        for candidate in vs_root.glob(f"*/*/VC/Tools/Llvm/x64/bin/{name}.exe"):
            if candidate.is_file():
                return str(candidate)

    die(
        f"could not find {name}. Install the Visual Studio C++ Clang tools "
        f"or set {override_key}."
    )
    return ""


def locate_newest_ghostty_install(build_dir: Path, archive_name: str) -> tuple[Path, Path]:
    if not build_dir.is_dir():
        die(f"build directory not found: {build_dir}")

    candidates: list[tuple[float, Path, Path]] = []
    for install_dir in build_dir.glob("libghostty-vt-sys*/out/ghostty-install"):
        archive = install_dir / "lib" / archive_name
        headers = install_dir / "include"
        if archive.is_file() and (headers / "ghostty" / "vt.h").is_file():
            candidates.append((archive.stat().st_mtime, archive, headers))

    # Cargo layouts may nest build-script hashes differently across versions.
    if not candidates:
        for install_dir in build_dir.rglob("ghostty-install"):
            if "libghostty-vt-sys" not in str(install_dir):
                continue
            archive = install_dir / "lib" / archive_name
            headers = install_dir / "include"
            if archive.is_file() and (headers / "ghostty" / "vt.h").is_file():
                candidates.append((archive.stat().st_mtime, archive, headers))

    if not candidates:
        die(f"no ghostty-install containing lib/{archive_name} under {build_dir}")

    candidates.sort(key=lambda item: item[0], reverse=True)
    _, archive, headers = candidates[0]
    return archive, headers


def strip_windows_archive(source: Path, destination: Path, env: dict[str, str]) -> None:
    ar = find_llvm_tool("llvm-ar", env)
    objcopy = find_llvm_tool("llvm-objcopy", env)

    members_out = run_checked([ar, "t", str(source)], env=env, capture_output=True).stdout
    members = [line.strip() for line in members_out.splitlines() if line.strip()]
    if not members:
        die(f"could not list archive members in {source}")

    names = [Path(member.replace("\\", "/")).name for member in members]
    if len(set(names)) != len(names):
        die(f"archive contains duplicate member names and cannot be safely repacked: {source}")

    with tempfile.TemporaryDirectory(prefix="niumadev-archive-") as temp_str:
        temp_dir = Path(temp_str)
        run_checked([ar, "x", str(source)], cwd=temp_dir, env=env)
        for name in names:
            # Zig bundles Windows import libraries (ntdll, kernel32) as archive
            # members. They are not object files and llvm-objcopy rejects them.
            if Path(name).suffix.lower() not in {".obj", ".o"}:
                continue
            run_checked([objcopy, "--strip-debug", name], cwd=temp_dir, env=env)

        if destination.exists():
            destination.unlink()
        run_checked([ar, "rcs", str(destination), *names], cwd=temp_dir, env=env)


def parse_version_tuple(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def strip_and_check_macos_archive(
    source: Path,
    destination: Path,
    expected_arch: str,
    deployment_target: str,
    env: dict[str, str],
) -> str:
    with tempfile.TemporaryDirectory(prefix="niumadev-archive-") as temp_str:
        work = Path(temp_str)
        staged = work / "libghostty-vt.a"
        shutil.copy2(source, staged)
        staged.chmod(staged.stat().st_mode | stat.S_IWUSR)

        run_checked(["strip", "-S", str(staged)], env=env)
        run_checked(["ranlib", str(staged)], env=env)

        lipo_proc = subprocess.run(
            ["lipo", "-archs", str(staged)],
            env=env,
            check=False,
            capture_output=True,
            text=True,
        )
        if lipo_proc.returncode != 0:
            lipo_proc = run_checked(["lipo", "-info", str(staged)], env=env, capture_output=True)
        archs = lipo_proc.stdout.strip().split()
        if expected_arch not in archs:
            die(f"archive architectures are {' '.join(archs)!r}, expected {expected_arch}")

        members_dir = work / "members"
        members_dir.mkdir()
        run_checked(["ar", "x", str(staged), "vt.o"], cwd=members_dir, env=env)
        vt_obj = members_dir / "vt.o"
        vt_obj.chmod(vt_obj.stat().st_mode | stat.S_IRUSR)

        otool_out = run_checked(["otool", "-l", str(vt_obj)], env=env, capture_output=True).stdout
        minos = ""
        in_build_version = False
        for line in otool_out.splitlines():
            stripped = line.strip()
            if "LC_BUILD_VERSION" in stripped:
                in_build_version = True
            elif in_build_version and stripped.startswith("minos "):
                minos = stripped.split()[1]
                break

        if not minos:
            die("could not read the minimum macOS version of vt.o")

        if parse_version_tuple(minos) > parse_version_tuple(deployment_target):
            die(
                f"archive requires macOS {minos}, newer than deployment target {deployment_target}"
            )

        home = env.get("HOME", "")
        if home and home.encode("utf-8") in staged.read_bytes():
            sys.stderr.write(f"warning: archive still mentions {home} after stripping\n")

        shutil.copy2(staged, destination)
        return minos


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--target",
        default=default_target(),
        help="Rust target triple whose prebuilt package to refresh",
    )
    parser.add_argument(
        "--optimize",
        choices=OPTIMIZE_MODES,
        default="ReleaseFast",
        help="Zig optimize mode (LIBGHOSTTY_VT_SYS_OPTIMIZE, default: ReleaseFast)",
    )
    parser.add_argument(
        "--zig-dir",
        default="",
        help="optional directory containing zig(.exe) to prepend to PATH",
    )
    parser.add_argument(
        "--skip-verify",
        action="store_true",
        help="skip the final NMD_USE_PREBUILT_LIBGHOSTTY=1 link test",
    )
    args = parser.parse_args()

    target = args.target
    is_windows = target in WINDOWS_TARGETS
    is_macos = target in MACOS_TARGETS
    if not is_windows and not is_macos:
        die(f"unsupported target {target!r}")
    if is_windows and sys.platform != "win32":
        die(f"target {target} must be packaged on Windows")
    if is_macos and sys.platform != "darwin":
        die(f"target {target} must be packaged on macOS")

    root_dir = Path(__file__).resolve().parent.parent
    prebuilt_root = root_dir / "third_party" / "libghostty-vt-sys" / "prebuilt"
    prebuilt_dir = prebuilt_root / target
    if is_windows and not prebuilt_dir.is_dir():
        die(f"no prebuilt package for target {target!r} at {prebuilt_dir}")

    env = dict(os.environ)
    if args.zig_dir:
        zig_dir = Path(args.zig_dir).resolve()
        if not zig_dir.is_dir():
            die(f"--zig-dir does not exist: {zig_dir}")
        env["PATH"] = f"{zig_dir}{os.pathsep}{env.get('PATH', '')}"

    if not shutil.which("zig", path=env.get("PATH")):
        die("zig not found on PATH. Install Zig or pass --zig-dir <dir containing zig>.")
    if not shutil.which("cargo", path=env.get("PATH")):
        die("cargo not found on PATH.")

    if shutil.which("rustup", path=env.get("PATH")):
        installed = run_checked(
            ["rustup", "target", "list", "--installed"],
            env=env,
            capture_output=True,
        ).stdout.splitlines()
        if target not in {line.strip() for line in installed}:
            die(f"Rust target {target} is not installed; run: rustup target add {target}")

    base_target_dir = Path(env["CARGO_TARGET_DIR"]) if env.get("CARGO_TARGET_DIR") else root_dir / "target"
    scratch_target_dir = base_target_dir / "libghostty-prebuilt"
    build_dir = scratch_target_dir / target / "debug" / "build"

    deployment_target = env.get("MACOSX_DEPLOYMENT_TARGET") or "13.0"
    if is_macos:
        env["MACOSX_DEPLOYMENT_TARGET"] = deployment_target

    # Build from source in a scratch target directory so regular builds keep their cache.
    print(f"==> Building libghostty-vt from source (optimize={args.optimize}, target={target})")
    build_env = dict(env)
    build_env["CARGO_TARGET_DIR"] = str(scratch_target_dir)
    build_env["NMD_USE_PREBUILT_LIBGHOSTTY"] = "0"
    build_env["LIBGHOSTTY_VT_SYS_OPTIMIZE"] = args.optimize
    build_env.pop("NMD_BUILD_LIBGHOSTTY_FROM_SOURCE", None)

    subprocess.run(
        ["cargo", "clean", "-p", "libghostty-vt-sys", "--target", target],
        cwd=root_dir,
        env=build_env,
        check=False,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    run_checked(
        ["cargo", "build", "-p", "libghostty-vt-sys", "--target", target],
        cwd=root_dir,
        env=build_env,
    )

    archive_name = "ghostty-vt-static.lib" if is_windows else "libghostty-vt.a"
    print(f"==> Locating built artifacts under {build_dir}")
    archive_src, headers_src = locate_newest_ghostty_install(build_dir, archive_name)
    size_mib = archive_src.stat().st_size / (1024 * 1024)
    print(f"    archive: {archive_src} ({size_mib:.2f} MiB)")
    print(f"    headers: {headers_src}")

    print(f"==> Updating prebuilt package at {prebuilt_dir}")
    dest_lib_dir = prebuilt_dir / "lib"
    dest_inc_dir = prebuilt_root / "include"
    dest_lib_dir.mkdir(parents=True, exist_ok=True)
    dest_inc_dir.mkdir(parents=True, exist_ok=True)
    dest_archive = dest_lib_dir / archive_name

    if is_windows:
        # libghostty-vt 1.1.0 folds simdutf and highway into ghostty-vt-static.lib,
        # so remove any leftover split dependency archives.
        for legacy in ("simdutf.lib", "highway.lib"):
            legacy_path = dest_lib_dir / legacy
            if legacy_path.exists():
                legacy_path.unlink()
        strip_windows_archive(archive_src, dest_archive, env)
        stripped_mib = dest_archive.stat().st_size / (1024 * 1024)
        print(f"    lib/{archive_name}: {stripped_mib:.2f} MiB")
    else:
        expected_arch = MACOS_TARGETS[target]
        minos = strip_and_check_macos_archive(
            archive_src,
            dest_archive,
            expected_arch,
            deployment_target,
            env,
        )
        stripped_mib = dest_archive.stat().st_size / (1024 * 1024)
        print(f"    lib/{archive_name}: {stripped_mib:.2f} MiB, {expected_arch}, macOS {minos} minimum")

    dest_ghostty_inc = dest_inc_dir / "ghostty"
    if dest_ghostty_inc.exists():
        shutil.rmtree(dest_ghostty_inc)
    shutil.copytree(headers_src / "ghostty", dest_ghostty_inc)

    # Clean up legacy per-target header copies so headers stay deduplicated under prebuilt/include.
    legacy_target_inc = prebuilt_dir / "include"
    if legacy_target_inc.exists():
        shutil.rmtree(legacy_target_inc)

    if not args.skip_verify:
        print("==> Verifying prebuilt link path (NMD_USE_PREBUILT_LIBGHOSTTY=1)")
        verify_env = dict(env)
        verify_env["CARGO_TARGET_DIR"] = str(scratch_target_dir)
        verify_env["NMD_USE_PREBUILT_LIBGHOSTTY"] = "1"
        verify_env.pop("LIBGHOSTTY_VT_SYS_OPTIMIZE", None)
        verify_env.pop("NMD_BUILD_LIBGHOSTTY_FROM_SOURCE", None)

        subprocess.run(
            ["cargo", "clean", "-p", "libghostty-vt-sys", "--target", target],
            cwd=root_dir,
            env=verify_env,
            check=False,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        run_checked(
            ["cargo", "test", "-p", "libghostty-vt-sys", "--target", target],
            cwd=root_dir,
            env=verify_env,
        )
        print("    prebuilt link OK")

    print("")
    print("Prebuilt updated. Review and commit:")
    print(f"  git add third_party/libghostty-vt-sys/prebuilt/include third_party/libghostty-vt-sys/prebuilt/{target}")
    print(f"  git status --short -- third_party/libghostty-vt-sys/prebuilt/include third_party/libghostty-vt-sys/prebuilt/{target}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
