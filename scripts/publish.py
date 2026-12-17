#!/usr/bin/env python3
"""Bump workspace patch version by commit count since the last vx.y.z tag,
update Cargo.lock with `cargo check`, verify lockfile diffs, commit, tag,
and push to the remote.
"""

from __future__ import annotations

import argparse
import copy
import dataclasses
import json
import re
import subprocess
import sys
from collections import defaultdict
from collections.abc import Sequence
from pathlib import Path
from typing import Any

SEMVER_XYZ_RE = re.compile(
    r"^(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)$"
)
TAG_VERSION_RE = re.compile(
    r"^v(?P<major>0|[1-9]\d*)\.(?P<minor>0|[1-9]\d*)\.(?P<patch>0|[1-9]\d*)$"
)
SECTION_HEADER_RE = re.compile(r"^\s*\[([^\[\]]+)\]\s*(?:#.*)?$")
ARRAY_TABLE_HEADER_RE = re.compile(r"^\s*\[\[([^\[\]]+)\]\]\s*(?:#.*)?$")
VERSION_LINE_RE = re.compile(
    r'^(\s*version\s*=\s*")([^"]+)("\s*(?:#.*)?(?:\r?\n)?)$'
)
KEY_VALUE_RE = re.compile(r"^\s*([A-Za-z0-9_.-]+)\s*=\s*(.+?)\s*$")
QUOTED_STRING_RE = re.compile(r'"(?:\\.|[^"\\])*"')
WORKSPACE_VERSION_TRUE_RE = re.compile(
    r"^\s*(?:version\.workspace\s*=\s*true|version\s*=\s*\{[^}]*\bworkspace\s*=\s*true\b[^}]*\})\s*(?:#.*)?$"
)
DECORATION_TAG_PREFIX = "tag: refs/tags/"
ALLOWED_WORKSPACE_VERSION_PACKAGES: frozenset[str] = frozenset(
    {"nmd_app", "nmd_shell_extension"}
)


class PublishError(RuntimeError):
    """Raised when any precondition, validation, or command fails."""


@dataclasses.dataclass(frozen=True)
class PublishResult:
    previous_tag: str
    commit_count: int
    old_version: str
    new_version: str
    new_tag: str
    remote: str
    commit_sha: str | None
    dry_run: bool


def run_git(
    *args: str,
    cwd: Path,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(
        ["git", *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if check and proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise PublishError(f"git {' '.join(args)} failed: {detail}")
    return proc


def resolve_repo_root(start_dir: Path) -> Path:
    out = run_git("rev-parse", "--show-toplevel", cwd=start_dir).stdout.strip()
    return Path(out)


def current_branch(repo_root: Path) -> str:
    proc = run_git("symbolic-ref", "--quiet", "--short", "HEAD", cwd=repo_root, check=False)
    if proc.returncode != 0:
        return ""
    return proc.stdout.strip()


def parse_porcelain_z(raw: str) -> list[tuple[str, str]]:
    """Parse `git status --porcelain=v1 -z` output into `(xy, path)` pairs."""
    if not raw:
        return []
    tokens = raw.split("\0")
    entries: list[tuple[str, str]] = []
    idx = 0
    while idx < len(tokens):
        entry = tokens[idx]
        idx += 1
        if not entry:
            continue
        status = entry[:2]
        path = entry[3:]
        entries.append((status, path))
        if "R" in status or "C" in status:
            idx += 1
    return entries


def ensure_clean_main_branch(repo_root: Path) -> None:
    branch = current_branch(repo_root)
    if branch != "main":
        found = branch if branch else "detached HEAD"
        raise PublishError(f"current branch must be 'main', found {found!r}")

    status_z = run_git(
        "status", "--porcelain=v1", "-z", "--untracked-files=all", cwd=repo_root
    ).stdout
    if status_z:
        pretty = run_git("status", "--short", "--untracked-files=all", cwd=repo_root).stdout.rstrip()
        raise PublishError(f"working tree is not clean:\n{pretty}")


def parse_semver_xyz(value: str) -> tuple[int, int, int]:
    match = SEMVER_XYZ_RE.match(value.strip())
    if not match:
        raise PublishError(f"version must be strict x.y.z SemVer, got {value!r}")
    return (
        int(match.group("major")),
        int(match.group("minor")),
        int(match.group("patch")),
    )


def parse_tag_version(tag: str) -> tuple[int, int, int] | None:
    match = TAG_VERSION_RE.match(tag)
    if not match:
        return None
    return (
        int(match.group("major")),
        int(match.group("minor")),
        int(match.group("patch")),
    )


def find_previous_release_tag(repo_root: Path) -> tuple[str, int]:
    """Find the nearest reachable `vx.y.z` tag on HEAD and its commit distance."""
    merged_tags = [
        line.strip()
        for line in run_git("tag", "--merged", "HEAD", cwd=repo_root).stdout.splitlines()
        if line.strip()
    ]
    valid_tags = {tag: parsed for tag in merged_tags if (parsed := parse_tag_version(tag)) is not None}
    if not valid_tags:
        raise PublishError("no reachable vx.y.z tag found on HEAD")

    if len(valid_tags) <= 32:
        candidates = list(valid_tags.keys())
    else:
        candidates = []
        seen: set[str] = set()
        log_out = run_git(
            "log",
            "--simplify-by-decoration",
            "--topo-order",
            "--decorate=full",
            "--format=%D",
            "HEAD",
            cwd=repo_root,
        ).stdout
        for line in log_out.splitlines():
            for part in line.split(", "):
                part = part.strip()
                if not part.startswith(DECORATION_TAG_PREFIX):
                    continue
                tag = part[len(DECORATION_TAG_PREFIX) :]
                if tag in valid_tags and tag not in seen:
                    seen.add(tag)
                    candidates.append(tag)
            if len(candidates) >= 32:
                break
        if not candidates:
            candidates = list(valid_tags.keys())

    best_tag: str | None = None
    best_key: tuple[int, int, int, int] | None = None
    best_count = 0

    for tag in candidates:
        count = int(
            run_git("rev-list", "--count", f"refs/tags/{tag}..HEAD", cwd=repo_root).stdout.strip()
        )
        major, minor, patch = valid_tags[tag]
        rank_key = (count, -major, -minor, -patch)
        if best_key is None or rank_key < best_key:
            best_key = rank_key
            best_tag = tag
            best_count = count

    assert best_tag is not None
    return best_tag, best_count


def _strip_toml_comment(line: str) -> str:
    in_string = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if ch == "\\" and in_string:
            escaped = True
            continue
        if ch == '"':
            in_string = not in_string
            continue
        if ch == "#" and not in_string:
            return line[:idx]
    return line


def _parse_toml_string(token: str) -> str:
    try:
        value = json.loads(token)
    except json.JSONDecodeError as exc:
        raise PublishError(f"invalid TOML string literal {token!r}: {exc}") from exc
    if not isinstance(value, str):
        raise PublishError(f"expected TOML string literal, got {token!r}")
    return value


def _parse_toml_scalar(token: str) -> Any:
    raw = _strip_toml_comment(token).strip()
    if raw.startswith('"') and raw.endswith('"'):
        return _parse_toml_string(raw)
    if raw == "true":
        return True
    if raw == "false":
        return False
    if re.fullmatch(r"-?\d+", raw):
        return int(raw)
    return raw


def _parse_toml_string_array(text: str, section_name: str, key_name: str) -> list[str]:
    """Read a string array `key_name = [...]` inside `[section_name]`."""
    lines = text.splitlines()
    current_section: str | None = None
    collecting = False
    buf: list[str] = []

    for line in lines:
        if not collecting:
            if ARRAY_TABLE_HEADER_RE.match(line):
                current_section = None
                continue
            header_match = SECTION_HEADER_RE.match(line)
            if header_match:
                current_section = header_match.group(1).strip()
                continue
            if current_section != section_name:
                continue
            kv = KEY_VALUE_RE.match(line)
            if not kv or kv.group(1) != key_name:
                continue
            rhs = _strip_toml_comment(kv.group(2)).strip()
            if not rhs.startswith("["):
                raise PublishError(f"expected array for [{section_name}].{key_name}")
            buf.append(rhs)
            if "]" in rhs:
                break
            collecting = True
        else:
            cleaned = _strip_toml_comment(line)
            buf.append(cleaned)
            if "]" in cleaned:
                break

    if not buf:
        return []
    combined = "\n".join(buf)
    end = combined.find("]")
    if end == -1:
        raise PublishError(f"unterminated array for [{section_name}].{key_name}")
    body = combined[1:end]
    return [_parse_toml_string(m.group(0)) for m in QUOTED_STRING_RE.finditer(body)]


def parse_cargo_lock(text: str) -> dict[str, Any]:
    """Parse Cargo.lock without requiring Python 3.11+ `tomllib`."""
    data: dict[str, Any] = {}
    current_table: dict[str, Any] = data
    lines = text.splitlines()
    idx = 0

    while idx < len(lines):
        raw_line = _strip_toml_comment(lines[idx]).strip()
        idx += 1
        if not raw_line:
            continue

        arr_match = ARRAY_TABLE_HEADER_RE.match(raw_line)
        if arr_match:
            table_name = arr_match.group(1).strip()
            entry: dict[str, Any] = {}
            data.setdefault(table_name, []).append(entry)
            current_table = entry
            continue

        sec_match = SECTION_HEADER_RE.match(raw_line)
        if sec_match:
            section_name = sec_match.group(1).strip()
            section: dict[str, Any] = {}
            data[section_name] = section
            current_table = section
            continue

        kv = KEY_VALUE_RE.match(raw_line)
        if not kv:
            raise PublishError(f"unsupported Cargo.lock line: {raw_line!r}")

        key = kv.group(1)
        rhs = kv.group(2).strip()
        if rhs.startswith("["):
            parts = [rhs]
            while "]" not in parts[-1]:
                if idx >= len(lines):
                    raise PublishError(f"unterminated array for Cargo.lock key {key!r}")
                parts.append(_strip_toml_comment(lines[idx]).strip())
                idx += 1
            combined = " ".join(parts)
            end = combined.find("]")
            body = combined[1:end]
            current_table[key] = [
                _parse_toml_string(m.group(0)) for m in QUOTED_STRING_RE.finditer(body)
            ]
        else:
            current_table[key] = _parse_toml_scalar(rhs)

    return data


def read_workspace_package_version(cargo_toml_text: str) -> str:
    current_section: str | None = None
    found: list[str] = []

    for line in cargo_toml_text.splitlines():
        if ARRAY_TABLE_HEADER_RE.match(line):
            current_section = None
            continue
        header_match = SECTION_HEADER_RE.match(line)
        if header_match:
            current_section = header_match.group(1).strip()
            continue
        if current_section == "workspace.package":
            ver_match = VERSION_LINE_RE.match(line)
            if ver_match:
                found.append(ver_match.group(2))

    if len(found) != 1:
        raise PublishError(
            f"expected 1 [workspace.package].version line in Cargo.toml, found {len(found)}"
        )
    return found[0]


def replace_workspace_package_version(
    cargo_toml_text: str,
    expected_old: str,
    new_version: str,
) -> str:
    """Replace `version = "..."` only within `[workspace.package]`, preserving layout."""
    lines = cargo_toml_text.splitlines(keepends=True)
    current_section: str | None = None
    replaced = 0
    out_lines: list[str] = []

    for line in lines:
        if ARRAY_TABLE_HEADER_RE.match(line):
            current_section = None
            out_lines.append(line)
            continue
        header_match = SECTION_HEADER_RE.match(line)
        if header_match:
            current_section = header_match.group(1).strip()
            out_lines.append(line)
            continue

        if current_section == "workspace.package":
            ver_match = VERSION_LINE_RE.match(line)
            if ver_match:
                found_old = ver_match.group(2)
                if found_old != expected_old:
                    raise PublishError(
                        f"expected [workspace.package].version {expected_old!r}, found {found_old!r}"
                    )
                out_lines.append(f"{ver_match.group(1)}{new_version}{ver_match.group(3)}")
                replaced += 1
                continue

        out_lines.append(line)

    if replaced != 1:
        raise PublishError(
            f"expected 1 version line in [workspace.package], found {replaced}"
        )

    updated_text = "".join(out_lines)
    verified = read_workspace_package_version(updated_text)
    if verified != new_version:
        raise PublishError(
            f"Cargo.toml verification failed: expected {new_version!r}, parsed {verified!r}"
        )
    return updated_text


def _read_workspace_version_package_name(cargo_toml_text: str) -> str | None:
    """Return `[package].name` if the manifest inherits `version.workspace = true`."""
    current_section: str | None = None
    pkg_name: str | None = None
    inherits_workspace_version = False

    for line in cargo_toml_text.splitlines():
        if ARRAY_TABLE_HEADER_RE.match(line):
            current_section = None
            continue
        header_match = SECTION_HEADER_RE.match(line)
        if header_match:
            current_section = header_match.group(1).strip()
            continue
        if current_section != "package":
            continue
        kv = KEY_VALUE_RE.match(line)
        if kv and kv.group(1) == "name":
            pkg_name = _parse_toml_string(_strip_toml_comment(kv.group(2)).strip())
        elif WORKSPACE_VERSION_TRUE_RE.match(line):
            inherits_workspace_version = True

    return pkg_name if inherits_workspace_version else None


def load_workspace_version_packages(repo_root: Path) -> set[str]:
    """Return all workspace package names whose version comes from `[workspace.package]`."""
    root_text = (repo_root / "Cargo.toml").read_text(encoding="utf-8")
    packages: set[str] = set()

    root_pkg_name = _read_workspace_version_package_name(root_text)
    if root_pkg_name:
        packages.add(root_pkg_name)

    excluded: set[Path] = set()
    for pattern in _parse_toml_string_array(root_text, "workspace", "exclude"):
        for matched in repo_root.glob(pattern):
            excluded.add(matched.resolve())

    for pattern in _parse_toml_string_array(root_text, "workspace", "members"):
        for member_dir in sorted(repo_root.glob(pattern)):
            if member_dir.resolve() in excluded:
                continue
            member_toml_path = member_dir / "Cargo.toml"
            if not member_toml_path.is_file():
                continue
            member_name = _read_workspace_version_package_name(
                member_toml_path.read_text(encoding="utf-8")
            )
            if member_name:
                packages.add(member_name)

    return packages


def validate_workspace_version_packages(workspace_packages: set[str]) -> None:
    """Reject internal library crates inheriting `[workspace.package].version`.

    Pinning internal crates to `0.1.0` keeps sccache and local incremental builds warm
    across release bumps while only stamping top-level deliverables.
    """
    unexpected = sorted(workspace_packages - ALLOWED_WORKSPACE_VERSION_PACKAGES)
    if unexpected:
        raise PublishError(
            "internal crate(s) must pin `version = \"0.1.0\"` instead of "
            "`version.workspace = true` (only "
            f"{', '.join(sorted(ALLOWED_WORKSPACE_VERSION_PACKAGES))} may inherit the "
            f"release version): {', '.join(unexpected)}"
        )


def _rewrite_dependency_entry(
    dep: str,
    workspace_packages: set[str],
    old_version: str,
    new_version: str,
) -> str:
    parts = dep.split(" ")
    if len(parts) == 2 and parts[0] in workspace_packages and parts[1] == old_version:
        return f"{parts[0]} {new_version}"
    return dep


def _pkg_sort_key(pkg: dict[str, Any]) -> tuple[str, str, str]:
    return (
        str(pkg.get("name", "")),
        str(pkg.get("version", "")),
        str(pkg.get("source", "")),
    )


def validate_cargo_lock_diff(
    old_lock_text: str,
    new_lock_text: str,
    workspace_packages: set[str],
    old_version: str,
    new_version: str,
) -> list[str]:
    """Return a list of unexpected Cargo.lock changes outside the workspace version bump."""
    violations: list[str] = []

    old_lock = parse_cargo_lock(old_lock_text)
    new_lock = parse_cargo_lock(new_lock_text)

    old_meta = {k: v for k, v in old_lock.items() if k != "package"}
    new_meta = {k: v for k, v in new_lock.items() if k != "package"}
    if old_meta != new_meta:
        violations.append(
            f"Cargo.lock top-level metadata changed: {old_meta!r} -> {new_meta!r}"
        )

    old_pkgs = old_lock.get("package", [])
    new_pkgs = new_lock.get("package", [])
    if not isinstance(old_pkgs, list) or not isinstance(new_pkgs, list):
        return ["Cargo.lock `package` entry is not a list"]

    expected_pkgs: list[dict[str, Any]] = []
    found_workspace_pkgs: set[str] = set()

    for pkg in old_pkgs:
        expected = copy.deepcopy(pkg)
        name = expected.get("name")
        is_local = "source" not in expected
        if name in workspace_packages and is_local:
            found_workspace_pkgs.add(name)
            if expected.get("version") != old_version:
                violations.append(
                    f"workspace package {name!r} in old Cargo.lock had version "
                    f"{expected.get('version')!r}, expected {old_version!r}"
                )
            expected["version"] = new_version

        deps = expected.get("dependencies")
        if isinstance(deps, list):
            expected["dependencies"] = [
                _rewrite_dependency_entry(dep, workspace_packages, old_version, new_version)
                if isinstance(dep, str)
                else dep
                for dep in deps
            ]
        expected_pkgs.append(expected)

    missing_workspace = sorted(workspace_packages - found_workspace_pkgs)
    if missing_workspace:
        violations.append(
            f"workspace packages missing from Cargo.lock: {', '.join(missing_workspace)}"
        )

    expected_by_key: dict[tuple[str, str | None], list[dict[str, Any]]] = defaultdict(list)
    new_by_key: dict[tuple[str, str | None], list[dict[str, Any]]] = defaultdict(list)

    for pkg in expected_pkgs:
        expected_by_key[(pkg.get("name", ""), pkg.get("source"))].append(pkg)
    for pkg in new_pkgs:
        new_by_key[(pkg.get("name", ""), pkg.get("source"))].append(pkg)

    all_keys = sorted(
        set(expected_by_key) | set(new_by_key),
        key=lambda item: (item[0], item[1] or ""),
    )

    for key in all_keys:
        pkg_name, source = key
        exp_list = sorted(expected_by_key.get(key, []), key=_pkg_sort_key)
        got_list = sorted(new_by_key.get(key, []), key=_pkg_sort_key)
        if exp_list == got_list:
            continue

        source_label = f" ({source})" if source else " (local)"
        if not exp_list:
            versions = ", ".join(str(p.get("version")) for p in got_list)
            violations.append(f"added package {pkg_name}{source_label}: version {versions}")
            continue
        if not got_list:
            versions = ", ".join(str(p.get("version")) for p in exp_list)
            violations.append(f"removed package {pkg_name}{source_label}: version {versions}")
            continue

        if len(exp_list) != len(got_list):
            exp_vers = [str(p.get("version")) for p in exp_list]
            got_vers = [str(p.get("version")) for p in got_list]
            violations.append(
                f"package count changed for {pkg_name}{source_label}: "
                f"expected versions {exp_vers}, got {got_vers}"
            )
            continue

        for exp_pkg, got_pkg in zip(exp_list, got_list):
            if exp_pkg == got_pkg:
                continue
            changed_fields = sorted(
                field
                for field in set(exp_pkg) | set(got_pkg)
                if exp_pkg.get(field) != got_pkg.get(field)
            )
            details = "; ".join(
                f"{field}: {exp_pkg.get(field)!r} -> {got_pkg.get(field)!r}"
                for field in changed_fields
            )
            violations.append(f"unexpected change in {pkg_name}{source_label}: {details}")

    if workspace_packages and old_lock_text == new_lock_text:
        violations.append("Cargo.lock was not modified after cargo check")

    return violations


def resolve_push_remote(repo_root: Path, remote_override: str | None) -> str:
    if remote_override:
        return remote_override
    proc = run_git("config", "--get", "branch.main.remote", cwd=repo_root, check=False)
    configured = proc.stdout.strip()
    return configured if configured else "origin"


def ensure_tag_absent(repo_root: Path, tag: str) -> None:
    proc = run_git("rev-parse", "--verify", "--quiet", f"refs/tags/{tag}", cwd=repo_root, check=False)
    if proc.returncode == 0:
        raise PublishError(f"tag {tag!r} already exists locally")


def restore_files(
    repo_root: Path,
    original_cargo_toml: bytes,
    original_cargo_lock: bytes,
    unstage: bool = False,
) -> None:
    if unstage:
        run_git("reset", "-q", "HEAD", "--", "Cargo.toml", "Cargo.lock", cwd=repo_root, check=False)
    (repo_root / "Cargo.toml").write_bytes(original_cargo_toml)
    (repo_root / "Cargo.lock").write_bytes(original_cargo_lock)


def publish(
    repo_root: Path,
    *,
    remote: str | None = None,
    dry_run: bool = False,
    bump_minor: bool = False,
    cargo_check_cmd: Sequence[str] = ("cargo", "check"),
) -> PublishResult:
    ensure_clean_main_branch(repo_root)

    prev_tag, commit_count = find_previous_release_tag(repo_root)
    if commit_count <= 0:
        raise PublishError(
            f"no new commits since last tag {prev_tag}; refusing to publish"
        )

    cargo_toml_path = repo_root / "Cargo.toml"
    cargo_lock_path = repo_root / "Cargo.lock"
    if not cargo_toml_path.is_file():
        raise PublishError(f"missing {cargo_toml_path}")
    if not cargo_lock_path.is_file():
        raise PublishError(f"missing {cargo_lock_path}")

    original_cargo_toml = cargo_toml_path.read_bytes()
    original_cargo_lock = cargo_lock_path.read_bytes()
    old_toml_text = original_cargo_toml.decode("utf-8")
    old_lock_text = original_cargo_lock.decode("utf-8")

    old_version = read_workspace_package_version(old_toml_text)
    major, minor, patch = parse_semver_xyz(old_version)
    new_minor = minor + 1 if bump_minor else minor
    new_version = f"{major}.{new_minor}.{patch + commit_count}"
    new_tag = f"v{new_version}"
    push_remote = resolve_push_remote(repo_root, remote)

    ensure_tag_absent(repo_root, new_tag)
    updated_toml_text = replace_workspace_package_version(old_toml_text, old_version, new_version)
    workspace_packages = load_workspace_version_packages(repo_root)
    validate_workspace_version_packages(workspace_packages)

    if dry_run:
        return PublishResult(
            previous_tag=prev_tag,
            commit_count=commit_count,
            old_version=old_version,
            new_version=new_version,
            new_tag=new_tag,
            remote=push_remote,
            commit_sha=None,
            dry_run=True,
        )

    staged = False
    try:
        # Preserve original line endings verbatim; `write_text` without `newline=""` doubles `\r`
        # into `\r\r\n` on Windows whenever `Cargo.toml` uses CRLF on disk.
        cargo_toml_path.write_bytes(updated_toml_text.encode("utf-8"))

        print(f"Running {' '.join(cargo_check_cmd)} to update Cargo.lock ...")
        check_proc = subprocess.run(list(cargo_check_cmd), cwd=repo_root, check=False)
        if check_proc.returncode != 0:
            raise PublishError(
                f"{' '.join(cargo_check_cmd)} failed with exit code {check_proc.returncode}"
            )

        status_z = run_git(
            "status", "--porcelain=v1", "-z", "--untracked-files=all", cwd=repo_root
        ).stdout
        changed_entries = parse_porcelain_z(status_z)
        unexpected_files = [
            f"{xy} {path}"
            for xy, path in changed_entries
            if path not in {"Cargo.toml", "Cargo.lock"} or xy == "??" or "D" in xy
        ]
        if unexpected_files:
            raise PublishError(
                "unexpected file changes after cargo check:\n" + "\n".join(unexpected_files)
            )

        new_lock_text = cargo_lock_path.read_text(encoding="utf-8")
        violations = validate_cargo_lock_diff(
            old_lock_text,
            new_lock_text,
            workspace_packages,
            old_version,
            new_version,
        )
        if violations:
            bullet_list = "\n".join(f"  - {item}" for item in violations)
            raise PublishError(
                f"Cargo.lock contains changes outside the {old_version} -> {new_version} "
                f"version bump:\n{bullet_list}"
            )

        run_git("add", "Cargo.toml", "Cargo.lock", cwd=repo_root)
        staged = True

        commit_title = f"chore: bump version {new_tag}"
        run_git("commit", "-m", commit_title, cwd=repo_root)
    except Exception:
        restore_files(repo_root, original_cargo_toml, original_cargo_lock, unstage=staged)
        sys.stderr.write("Restored Cargo.toml and Cargo.lock after failure.\n")
        raise

    commit_sha = run_git("rev-parse", "--short", "HEAD", cwd=repo_root).stdout.strip()
    run_git("tag", "-a", new_tag, "-m", f"Release {new_tag}", cwd=repo_root)

    push_proc = run_git(
        "push",
        "--atomic",
        push_remote,
        "refs/heads/main",
        f"refs/tags/{new_tag}",
        cwd=repo_root,
        check=False,
    )
    if push_proc.returncode != 0:
        detail = (push_proc.stderr or push_proc.stdout).strip()
        raise PublishError(
            f"commit {commit_sha} and tag {new_tag} were created locally, "
            f"but pushing to {push_remote!r} failed:\n{detail}"
        )

    return PublishResult(
        previous_tag=prev_tag,
        commit_count=commit_count,
        old_version=old_version,
        new_version=new_version,
        new_tag=new_tag,
        remote=push_remote,
        commit_sha=commit_sha,
        dry_run=False,
    )


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--remote",
        default=None,
        help="git remote to push branch and tag to (defaults to main upstream or origin)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="validate preconditions and print the planned bump without changing files",
    )
    parser.add_argument(
        "--bump-minor",
        action="store_true",
        help="increment the minor version by 1 while keeping the computed patch (e.g. 3.0.56 -> 3.1.56)",
    )
    args = parser.parse_args(argv)

    try:
        repo_root = resolve_repo_root(Path.cwd())
        result = publish(
            repo_root,
            remote=args.remote,
            dry_run=args.dry_run,
            bump_minor=args.bump_minor,
        )
    except PublishError as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 1

    action = "Planned publish (dry-run)" if result.dry_run else "Published"
    print(f"{action}: {result.old_version} -> {result.new_version} (tag {result.new_tag})")
    print(f"  Previous tag: {result.previous_tag} ({result.commit_count} commits ahead)")
    if result.commit_sha:
        print(f"  Commit:       {result.commit_sha} (chore: bump version {result.new_tag})")
        print(f"  Pushed to:    {result.remote} (main + {result.new_tag})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
