#!/usr/bin/env python3
"""Compute the next `vx.y.z` release tag from commit count since the previous
`vx.y.z` tag, verify all workspace crates stay pinned to `0.1.0`, tag HEAD,
and push `main` and the new tag atomically to the remote.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import re
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path

from release_version_common import find_latest_release_tag, parse_tag_version

PINNED_CRATE_VERSION = "0.1.0"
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


def read_workspace_package_version(cargo_toml_text: str) -> str | None:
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

    if len(found) > 1:
        raise PublishError(
            f"expected at most 1 [workspace.package].version line in Cargo.toml, found {len(found)}"
        )
    return found[0] if found else None


def _read_package_version_info(cargo_toml_text: str) -> tuple[str | None, str | None, bool]:
    """Return `(pkg_name, explicit_version, inherits_workspace_version)` from `[package]`."""
    current_section: str | None = None
    pkg_name: str | None = None
    explicit_version: str | None = None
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
        else:
            ver_match = VERSION_LINE_RE.match(line)
            if ver_match:
                explicit_version = ver_match.group(2)

    return pkg_name, explicit_version, inherits_workspace_version


def validate_pinned_workspace_versions(repo_root: Path) -> None:
    """Verify `[workspace.package].version` and all workspace crates stay pinned to `0.1.0`.

    Keeping every workspace crate pinned to `0.1.0` keeps Cargo unit hashes and
    local incremental caches stable across releases; release builds derive the
    real version from git tags and inject it via `NIUMADEV_VERSION`.
    """
    root_text = (repo_root / "Cargo.toml").read_text(encoding="utf-8")
    ws_version = read_workspace_package_version(root_text)
    if ws_version is not None and ws_version != PINNED_CRATE_VERSION:
        raise PublishError(
            f"[workspace.package].version must stay pinned to {PINNED_CRATE_VERSION!r} "
            f"(found {ws_version!r}; release versions are derived from git tags)"
        )

    excluded: set[Path] = set()
    for pattern in _parse_toml_string_array(root_text, "workspace", "exclude"):
        for matched in repo_root.glob(pattern):
            excluded.add(matched.resolve())

    bad_crates: list[str] = []
    for pattern in _parse_toml_string_array(root_text, "workspace", "members"):
        for member_dir in sorted(repo_root.glob(pattern)):
            if member_dir.resolve() in excluded:
                continue
            member_toml_path = member_dir / "Cargo.toml"
            if not member_toml_path.is_file():
                continue
            name, explicit_ver, inherits_ws = _read_package_version_info(
                member_toml_path.read_text(encoding="utf-8")
            )
            label = name or str(member_dir.relative_to(repo_root))
            if inherits_ws:
                if ws_version != PINNED_CRATE_VERSION:
                    bad_crates.append(f"{label} (inherits missing/non-{PINNED_CRATE_VERSION} workspace version)")
            elif explicit_ver != PINNED_CRATE_VERSION:
                bad_crates.append(f"{label} ({explicit_ver!r})")

    if bad_crates:
        raise PublishError(
            f"all workspace crates must resolve to {PINNED_CRATE_VERSION!r} "
            "(via `version.workspace = true`): " + ", ".join(bad_crates)
        )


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


def publish(
    repo_root: Path,
    *,
    remote: str | None = None,
    dry_run: bool = False,
    bump_minor: bool = False,
) -> PublishResult:
    ensure_clean_main_branch(repo_root)

    try:
        prev_tag, commit_count = find_latest_release_tag(repo_root)
    except RuntimeError as exc:
        raise PublishError(str(exc)) from exc

    if commit_count <= 0:
        raise PublishError(
            f"no new commits since last tag {prev_tag}; refusing to publish"
        )

    parsed = parse_tag_version(prev_tag)
    if parsed is None:
        raise PublishError(f"unexpected tag format: {prev_tag!r}")
    major, minor, patch = parsed
    old_version = f"{major}.{minor}.{patch}"
    new_minor = minor + 1 if bump_minor else minor
    new_version = f"{major}.{new_minor}.{patch + commit_count}"
    new_tag = f"v{new_version}"
    push_remote = resolve_push_remote(repo_root, remote)

    ensure_tag_absent(repo_root, new_tag)
    validate_pinned_workspace_versions(repo_root)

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
            f"tag {new_tag} was created locally on {commit_sha}, "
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
        help="validate preconditions and print the planned tag without creating or pushing it",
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
        print(f"  Tagged HEAD:  {result.commit_sha}")
        print(f"  Pushed to:    {result.remote} (main + {result.new_tag})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
