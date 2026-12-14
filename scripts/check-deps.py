#!/usr/bin/env python3
"""Check and optionally upgrade Cargo.toml and web/package.json dependencies.

Queries the crates.io sparse index and the npm registry concurrently without
third-party Python packages, compares declared and locked versions against the
latest published releases, prints a summary table, and prompts before applying
updates. Git and local path dependencies are skipped.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

USER_AGENT = "niumadev-check-deps/1.0 (https://github.com/f32y/NiuMaDev)"
CRATES_INDEX_BASE = "https://index.crates.io"
NPM_REGISTRY_BASE = "https://registry.npmjs.org"
HTTP_TIMEOUT_SECONDS = 20
MAX_RETRIES = 3
RETRYABLE_STATUS_CODES = frozenset({429, 500, 502, 503, 504})
CACHE_DIR = Path(tempfile.gettempdir()) / "niumadev-check-deps-cache"

SEMVER_RE = re.compile(
    r"^(?P<major>0|[1-9]\d*)"
    r"(?:\.(?P<minor>0|[1-9]\d*))?"
    r"(?:\.(?P<patch>0|[1-9]\d*))?"
    r"(?:-(?P<pre>[0-9A-Za-z.-]+))?"
    r"(?:\+(?P<build>[0-9A-Za-z.-]+))?$"
)

REQ_PREFIX_RE = re.compile(r"^(?P<op>\^|~|=|>=|<=|>|<)?\s*(?P<ver>.+)$")

TOML_SECTION_RE = re.compile(r"^\s*\[(?P<header>[^\]]+)\]\s*(?:#.*)?$")
DEP_SECTIONS = ("dependencies", "dev-dependencies", "build-dependencies")
NON_REGISTRY_NPM_PREFIXES = (
    "workspace:",
    "file:",
    "link:",
    "portal:",
    "patch:",
    "git+",
    "http://",
    "https://",
    "github:",
    "npm:",
)


@dataclass(frozen=True)
class SemVer:
    major: int
    minor: int
    patch: int
    pre: tuple[int | str, ...] = ()
    raw: str = ""

    @property
    def is_prerelease(self) -> bool:
        return bool(self.pre)

    def sort_key(self) -> tuple[int, int, int, int, tuple[tuple[int, int | str], ...]]:
        # SemVer 2.0.0: a normal version has higher precedence than a prerelease
        # with the same major.minor.patch; numeric prerelease identifiers sort
        # before alphanumeric identifiers.
        pre_flag = 0 if self.pre else 1
        pre_key = tuple(
            (0, part) if isinstance(part, int) else (1, part) for part in self.pre
        )
        return (self.major, self.minor, self.patch, pre_flag, pre_key)

    def __lt__(self, other: SemVer) -> bool:
        return self.sort_key() < other.sort_key()

    def __le__(self, other: SemVer) -> bool:
        return self.sort_key() <= other.sort_key()

    def __gt__(self, other: SemVer) -> bool:
        return self.sort_key() > other.sort_key()

    def __ge__(self, other: SemVer) -> bool:
        return self.sort_key() >= other.sort_key()

    def __eq__(self, other: object) -> bool:
        if not isinstance(other, SemVer):
            return NotImplemented
        return self.sort_key() == other.sort_key()

    def __str__(self) -> str:
        return self.raw or f"{self.major}.{self.minor}.{self.patch}"


@dataclass(frozen=True)
class Dependency:
    ecosystem: str  # "cargo" or "npm"
    manifest: Path  # relative to repo root
    section: str  # e.g. "workspace.dependencies", "dependencies", "devDependencies"
    key: str  # key in manifest
    package: str  # real package name on registry
    req: str  # declared version requirement
    locked: str | None  # resolved version from lockfile


@dataclass
class CheckResult:
    dep: Dependency
    latest: str | None = None
    compat: str | None = None
    yanked: bool = False
    status: str = "unknown"  # up-to-date, compat, major, pinned, yanked, error
    new_req: str | None = None
    error: str | None = None

    @property
    def needs_upgrade(self) -> bool:
        return self.status in ("compat", "major", "pinned", "yanked") and (
            self.latest is not None
        )


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def parse_semver(text: str) -> SemVer | None:
    match = SEMVER_RE.match(text.strip())
    if not match:
        return None
    major = int(match.group("major"))
    minor = int(match.group("minor") or 0)
    patch = int(match.group("patch") or 0)
    pre_raw = match.group("pre")
    pre: tuple[int | str, ...] = ()
    if pre_raw:
        parts: list[int | str] = []
        for token in pre_raw.split("."):
            parts.append(int(token) if token.isdigit() else token)
        pre = tuple(parts)
    return SemVer(major=major, minor=minor, patch=patch, pre=pre, raw=text.strip())


def parse_req_parts(req: str) -> tuple[str, str, int] | None:
    """Split a simple version requirement into (operator, version_str, component_count)."""
    stripped = req.strip()
    if "," in stripped or " " in stripped or "||" in stripped or "*" in stripped:
        return None
    match = REQ_PREFIX_RE.match(stripped)
    if not match:
        return None
    op = match.group("op") or ""
    ver = match.group("ver").strip()
    if parse_semver(ver) is None:
        return None
    base = ver.split("-", 1)[0].split("+", 1)[0]
    count = len(base.split("."))
    return op, ver, count


def caret_upper_bound(ver: SemVer, count: int) -> tuple[int, int, int]:
    if ver.major > 0:
        return (ver.major + 1, 0, 0)
    if count == 1:
        return (1, 0, 0)
    if ver.minor > 0:
        return (0, ver.minor + 1, 0)
    if count == 2:
        return (0, 1, 0)
    return (0, 0, ver.patch + 1)


def satisfies_req(version: SemVer, req: str, ecosystem: str) -> bool:
    parts = parse_req_parts(req)
    if parts is None:
        return False
    op, ver_str, count = parts
    req_ver = parse_semver(ver_str)
    if req_ver is None:
        return False

    # Prerelease versions only satisfy requirements with matching major.minor.patch
    # and a prerelease tag, matching Cargo and npm semantics.
    if version.is_prerelease and not req_ver.is_prerelease:
        return False
    if version.is_prerelease and req_ver.is_prerelease:
        if (version.major, version.minor, version.patch) != (
            req_ver.major,
            req_ver.minor,
            req_ver.patch,
        ):
            return False

    effective_op = op or ("^" if ecosystem == "cargo" else "=")
    if effective_op == "=":
        if count == 1:
            return version.major == req_ver.major
        if count == 2:
            return (version.major, version.minor) == (req_ver.major, req_ver.minor)
        return version == req_ver
    if effective_op == "^":
        upper = caret_upper_bound(req_ver, count)
        return version >= req_ver and (version.major, version.minor, version.patch) < upper
    if effective_op == "~":
        if count == 1:
            upper = (req_ver.major + 1, 0, 0)
        else:
            upper = (req_ver.major, req_ver.minor + 1, 0)
        return version >= req_ver and (version.major, version.minor, version.patch) < upper
    if effective_op == ">=":
        return version >= req_ver
    if effective_op == ">":
        return version > req_ver
    if effective_op == "<=":
        return version <= req_ver
    if effective_op == "<":
        return version < req_ver
    return False


def format_upgraded_req(old_req: str, target_str: str, ecosystem: str) -> str:
    """Format a new requirement string preserving operator and precision style."""
    target = parse_semver(target_str)
    parts = parse_req_parts(old_req)
    if target is None or parts is None:
        return target_str

    op, _, count = parts
    if ecosystem == "npm":
        return f"{op}{target_str}"

    if op == "=" or target.is_prerelease or count >= 3:
        return f"{op}{target_str}"

    if count == 2:
        if target.major == 0 and target.minor == 0:
            return f"{op}{target_str}"
        return f"{op}{target.major}.{target.minor}"

    # Single-component requirement such as "2": stay single-component for >=1.0.0.
    if target.major > 0:
        return f"{op}{target.major}"
    return f"{op}{target.major}.{target.minor}"


def find_repo_root() -> Path:
    proc = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode == 0 and proc.stdout.strip():
        return Path(proc.stdout.strip())
    return Path.cwd()


def load_cargo_lock(root: Path) -> dict[str, list[SemVer]]:
    lock_path = root / "Cargo.lock"
    if not lock_path.is_file():
        return {}
    data = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    versions_by_name: dict[str, list[SemVer]] = {}
    for pkg in data.get("package", []):
        source = pkg.get("source", "")
        if not source.startswith("registry+"):
            continue
        name = pkg.get("name")
        vers = pkg.get("version")
        if not name or not vers:
            continue
        parsed = parse_semver(vers)
        if parsed is not None:
            versions_by_name.setdefault(name, []).append(parsed)
    for versions in versions_by_name.values():
        versions.sort()
    return versions_by_name


def pick_locked_cargo_version(
    locked_map: dict[str, list[SemVer]], package: str, req: str
) -> str | None:
    candidates = locked_map.get(package)
    if not candidates:
        return None
    matching = [v for v in candidates if satisfies_req(v, req, "cargo")]
    if matching:
        return str(matching[-1])
    return str(candidates[-1])


def extract_cargo_deps_from_table(
    manifest_rel: Path,
    section: str,
    table: dict[str, Any],
    locked_map: dict[str, list[SemVer]],
) -> list[Dependency]:
    deps: list[Dependency] = []
    for key, spec in table.items():
        if isinstance(spec, str):
            req = spec
            package = key
        elif isinstance(spec, dict):
            if spec.get("workspace") is True:
                continue
            if "git" in spec or "path" in spec:
                continue
            version = spec.get("version")
            if not isinstance(version, str):
                continue
            req = version
            package = spec.get("package", key)
        else:
            continue

        locked = pick_locked_cargo_version(locked_map, package, req)
        deps.append(
            Dependency(
                ecosystem="cargo",
                manifest=manifest_rel,
                section=section,
                key=key,
                package=package,
                req=req,
                locked=locked,
            )
        )
    return deps


def collect_cargo_dependencies(root: Path) -> list[Dependency]:
    root_toml = root / "Cargo.toml"
    if not root_toml.is_file():
        return []

    locked_map = load_cargo_lock(root)
    root_data = tomllib.loads(root_toml.read_text(encoding="utf-8"))
    deps: list[Dependency] = []

    workspace = root_data.get("workspace", {})
    ws_deps = workspace.get("dependencies", {})
    if isinstance(ws_deps, dict):
        deps.extend(
            extract_cargo_deps_from_table(
                Path("Cargo.toml"), "workspace.dependencies", ws_deps, locked_map
            )
        )

    member_paths: list[Path] = []
    seen_manifests: set[Path] = {Path("Cargo.toml")}
    for pattern in workspace.get("members", []):
        if any(ch in pattern for ch in "*?["):
            for candidate in sorted(root.glob(pattern)):
                manifest = candidate / "Cargo.toml"
                if manifest.is_file():
                    member_paths.append(manifest)
        else:
            manifest = root / pattern / "Cargo.toml"
            if manifest.is_file():
                member_paths.append(manifest)

    for manifest in member_paths:
        rel = manifest.relative_to(root)
        if rel in seen_manifests:
            continue
        seen_manifests.add(rel)
        data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        for sec in DEP_SECTIONS:
            table = data.get(sec)
            if isinstance(table, dict):
                deps.extend(extract_cargo_deps_from_table(rel, sec, table, locked_map))
        targets = data.get("target", {})
        if isinstance(targets, dict):
            for cfg, target_table in targets.items():
                if not isinstance(target_table, dict):
                    continue
                for sec in DEP_SECTIONS:
                    table = target_table.get(sec)
                    if isinstance(table, dict):
                        section_name = f"target.{cfg}.{sec}"
                        deps.extend(
                            extract_cargo_deps_from_table(
                                rel, section_name, table, locked_map
                            )
                        )

    return deps


def load_pnpm_lock_versions(lock_path: Path) -> dict[tuple[str, str], str]:
    """Read locked versions for the root importer from pnpm-lock.yaml v9."""
    if not lock_path.is_file():
        return {}

    versions: dict[tuple[str, str], str] = {}
    in_importers = False
    in_root_importer = False
    current_section: str | None = None
    current_pkg: str | None = None

    for raw_line in lock_path.read_text(encoding="utf-8").splitlines():
        if not raw_line.strip() or raw_line.lstrip().startswith("#"):
            continue
        indent = len(raw_line) - len(raw_line.lstrip(" "))
        stripped = raw_line.strip()

        if indent == 0:
            in_importers = stripped == "importers:"
            in_root_importer = False
            current_section = None
            current_pkg = None
            continue

        if not in_importers:
            continue

        if indent == 2:
            in_root_importer = stripped in (".:", "'.':", '".":')
            current_section = None
            current_pkg = None
            continue

        if not in_root_importer:
            continue

        if indent == 4:
            if stripped in ("dependencies:", "devDependencies:", "optionalDependencies:"):
                current_section = stripped[:-1]
            else:
                current_section = None
            current_pkg = None
            continue

        if current_section is None:
            continue

        if indent == 6 and stripped.endswith(":"):
            pkg_name = stripped[:-1].strip().strip("'\"")
            current_pkg = pkg_name
            continue

        if indent == 8 and current_pkg is not None and stripped.startswith("version:"):
            val = stripped.split(":", 1)[1].strip().strip("'\"")
            # Strip pnpm peer-dependency suffix such as "4.3.5(vite@6.4.6)".
            val = val.split("(", 1)[0].strip()
            versions[(current_section, current_pkg)] = val

    return versions


def collect_npm_dependencies(root: Path) -> list[Dependency]:
    pkg_json = root / "web" / "package.json"
    if not pkg_json.is_file():
        return []

    data = json.loads(pkg_json.read_text(encoding="utf-8"))
    locked_map = load_pnpm_lock_versions(root / "web" / "pnpm-lock.yaml")
    rel = pkg_json.relative_to(root)
    deps: list[Dependency] = []

    for section in ("dependencies", "devDependencies"):
        table = data.get(section)
        if not isinstance(table, dict):
            continue
        for pkg, req in table.items():
            if not isinstance(req, str):
                continue
            if req.startswith(NON_REGISTRY_NPM_PREFIXES):
                continue
            locked = locked_map.get((section, pkg))
            deps.append(
                Dependency(
                    ecosystem="npm",
                    manifest=rel,
                    section=section,
                    key=pkg,
                    package=pkg,
                    req=req,
                    locked=locked,
                )
            )
    return deps


def crates_index_url(crate_name: str) -> str:
    lower = crate_name.lower()
    length = len(lower)
    if length == 1:
        prefix = f"1/{lower}"
    elif length == 2:
        prefix = f"2/{lower}"
    elif length == 3:
        prefix = f"3/{lower[0]}/{lower}"
    else:
        prefix = f"{lower[:2]}/{lower[2:4]}/{lower}"
    return f"{CRATES_INDEX_BASE}/{prefix}"


def cache_paths(url: str, accept: str | None) -> tuple[Path, Path]:
    digest = hashlib.sha256(f"{url}\n{accept or ''}".encode("utf-8")).hexdigest()
    return CACHE_DIR / f"{digest}.meta.json", CACHE_DIR / f"{digest}.body"


def read_http_cache(url: str, accept: str | None) -> tuple[dict[str, str], bytes] | None:
    meta_path, body_path = cache_paths(url, accept)
    try:
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        body = body_path.read_bytes()
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(meta, dict):
        return None
    return meta, body


def write_http_cache(
    url: str, accept: str | None, meta: dict[str, str], body: bytes
) -> None:
    try:
        CACHE_DIR.mkdir(parents=True, exist_ok=True)
        meta_path, body_path = cache_paths(url, accept)
        # Write via per-call temporary files before atomic replace so concurrent
        # worker threads never observe partially written cache entries.
        tmp_body = CACHE_DIR / f"{body_path.name}.{os.getpid()}.{random.randint(0, 1_000_000)}.tmp"
        tmp_meta = CACHE_DIR / f"{meta_path.name}.{os.getpid()}.{random.randint(0, 1_000_000)}.tmp"
        tmp_body.write_bytes(body)
        os.replace(tmp_body, body_path)
        tmp_meta.write_text(json.dumps(meta), encoding="utf-8")
        os.replace(tmp_meta, meta_path)
    except OSError:
        pass


def retry_delay(attempt: int, retry_after: str | None) -> float:
    if retry_after:
        try:
            return min(30.0, max(0.5, float(retry_after.strip())))
        except ValueError:
            pass
    return (1.0 * (2**attempt)) + random.uniform(0.0, 0.25)


def fetch_url(url: str, accept: str | None = None, use_cache: bool = True) -> bytes:
    cached = read_http_cache(url, accept) if use_cache else None
    headers = {"User-Agent": USER_AGENT}
    if accept:
        headers["Accept"] = accept
    if cached is not None:
        meta, _ = cached
        if etag := meta.get("etag"):
            headers["If-None-Match"] = etag
        if last_modified := meta.get("last_modified"):
            headers["If-Modified-Since"] = last_modified

    for attempt in range(MAX_RETRIES + 1):
        request = urllib.request.Request(url, headers=headers)
        try:
            with urllib.request.urlopen(request, timeout=HTTP_TIMEOUT_SECONDS) as response:
                body = response.read()
                if use_cache:
                    new_meta: dict[str, str] = {}
                    if etag := response.headers.get("ETag"):
                        new_meta["etag"] = etag
                    if last_modified := response.headers.get("Last-Modified"):
                        new_meta["last_modified"] = last_modified
                    if new_meta:
                        write_http_cache(url, accept, new_meta, body)
                return body
        except urllib.error.HTTPError as err:
            if err.code == 304 and cached is not None:
                return cached[1]
            if err.code in RETRYABLE_STATUS_CODES and attempt < MAX_RETRIES:
                delay = retry_delay(attempt, err.headers.get("Retry-After"))
                time.sleep(delay)
                continue
            raise
        except (urllib.error.URLError, TimeoutError):
            if attempt < MAX_RETRIES:
                time.sleep(retry_delay(attempt, None))
                continue
            raise

    raise RuntimeError(f"unreachable retry loop for {url}")


def fetch_crate_versions(
    crate_name: str, use_cache: bool = True
) -> list[tuple[SemVer, bool]]:
    body = fetch_url(crates_index_url(crate_name), use_cache=use_cache).decode(
        "utf-8", errors="replace"
    )
    versions: list[tuple[SemVer, bool]] = []
    for line in body.splitlines():
        line = line.strip()
        if not line:
            continue
        entry = json.loads(line)
        vers = entry.get("vers")
        if not isinstance(vers, str):
            continue
        parsed = parse_semver(vers)
        if parsed is not None:
            versions.append((parsed, bool(entry.get("yanked", False))))
    versions.sort(key=lambda item: item[0])
    return versions


def fetch_npm_versions(
    package_name: str, use_cache: bool = True
) -> tuple[str | None, list[SemVer]]:
    encoded = urllib.parse.quote(package_name, safe="@")
    url = f"{NPM_REGISTRY_BASE}/{encoded}"
    raw = fetch_url(
        url,
        accept="application/vnd.npm.install-v1+json",
        use_cache=use_cache,
    )
    data = json.loads(raw.decode("utf-8"))
    dist_tags = data.get("dist-tags", {})
    latest_tag = dist_tags.get("latest") if isinstance(dist_tags, dict) else None
    parsed_versions: list[SemVer] = []
    for ver_str in data.get("versions", {}).keys():
        parsed = parse_semver(ver_str)
        if parsed is not None:
            parsed_versions.append(parsed)
    parsed_versions.sort()
    return latest_tag, parsed_versions


def evaluate_cargo_dep(
    dep: Dependency, versions: list[tuple[SemVer, bool]]
) -> CheckResult:
    result = CheckResult(dep=dep)
    if not versions:
        result.status = "error"
        result.error = "no versions found in crates.io index"
        return result

    yanked_set = {str(v) for v, yanked in versions if yanked}
    active = [v for v, yanked in versions if not yanked]
    if not active:
        result.status = "error"
        result.error = "all published versions are yanked"
        return result

    if dep.locked and dep.locked in yanked_set:
        result.yanked = True

    req_parts = parse_req_parts(dep.req)
    req_ver = parse_semver(req_parts[1]) if req_parts else None
    locked_ver = parse_semver(dep.locked) if dep.locked else None
    current_is_pre = (req_ver is not None and req_ver.is_prerelease) or (
        locked_ver is not None and locked_ver.is_prerelease
    )

    stable = [v for v in active if not v.is_prerelease]
    if current_is_pre:
        # Prefer a stable release once it reaches or passes the prerelease;
        # otherwise compare against the highest prerelease.
        base_ver = locked_ver or req_ver
        newer_stable = [v for v in stable if base_ver is None or v >= base_ver]
        latest_ver = newer_stable[-1] if newer_stable else active[-1]
    else:
        latest_ver = stable[-1] if stable else active[-1]

    compat_candidates = [v for v in active if satisfies_req(v, dep.req, "cargo")]
    compat_ver = compat_candidates[-1] if compat_candidates else None

    result.latest = str(latest_ver)
    result.compat = str(compat_ver) if compat_ver else None

    current_ver = locked_ver or req_ver
    if current_ver is None:
        result.status = "error"
        result.error = f"unsupported version requirement: {dep.req}"
        return result

    if result.yanked:
        result.status = "yanked"
        if not satisfies_req(latest_ver, dep.req, "cargo"):
            result.new_req = format_upgraded_req(dep.req, result.latest, "cargo")
        return result

    if current_ver >= latest_ver:
        result.status = "up-to-date"
        return result

    is_pinned = req_parts is not None and req_parts[0] == "="
    if satisfies_req(latest_ver, dep.req, "cargo"):
        result.status = "compat"
        # For 3-component specs like "0.12.24", bump the manifest too so minimum
        # versions stay current; shorter specs like "1.0" stay unchanged and only
        # update Cargo.lock.
        if req_parts is not None and req_parts[2] >= 3:
            candidate = format_upgraded_req(dep.req, result.latest, "cargo")
            if candidate != dep.req:
                result.new_req = candidate
    else:
        result.status = "pinned" if is_pinned else "major"
        result.new_req = format_upgraded_req(dep.req, result.latest, "cargo")

    return result


def evaluate_npm_dep(
    dep: Dependency, latest_tag: str | None, versions: list[SemVer]
) -> CheckResult:
    result = CheckResult(dep=dep)
    if not versions:
        result.status = "error"
        result.error = "no versions found on npm registry"
        return result

    req_parts = parse_req_parts(dep.req)
    req_ver = parse_semver(req_parts[1]) if req_parts else None
    locked_ver = parse_semver(dep.locked) if dep.locked else None
    current_ver = locked_ver or req_ver

    latest_ver = parse_semver(latest_tag) if latest_tag else None
    if latest_ver is None:
        stable = [v for v in versions if not v.is_prerelease]
        latest_ver = stable[-1] if stable else versions[-1]

    compat_candidates = [v for v in versions if satisfies_req(v, dep.req, "npm")]
    compat_ver = compat_candidates[-1] if compat_candidates else None

    result.latest = str(latest_ver)
    result.compat = str(compat_ver) if compat_ver else None

    if current_ver is None:
        result.status = "error"
        result.error = f"unsupported version requirement: {dep.req}"
        return result

    if current_ver >= latest_ver:
        result.status = "up-to-date"
        return result

    if satisfies_req(latest_ver, dep.req, "npm"):
        result.status = "compat"
    else:
        is_pinned = req_parts is not None and req_parts[0] in ("", "=")
        result.status = "pinned" if is_pinned else "major"

    candidate = format_upgraded_req(dep.req, result.latest, "npm")
    if candidate != dep.req:
        result.new_req = candidate
    return result


def check_all(
    deps: list[Dependency], jobs: int, use_cache: bool = True
) -> list[CheckResult]:
    cargo_packages = sorted({d.package for d in deps if d.ecosystem == "cargo"})
    npm_packages = sorted({d.package for d in deps if d.ecosystem == "npm"})

    cargo_cache: dict[str, list[tuple[SemVer, bool]] | Exception] = {}
    npm_cache: dict[str, tuple[str | None, list[SemVer]] | Exception] = {}

    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, jobs)) as pool:
        future_map: dict[concurrent.futures.Future[Any], tuple[str, str]] = {}
        for pkg in cargo_packages:
            future_map[pool.submit(fetch_crate_versions, pkg, use_cache)] = ("cargo", pkg)
        for pkg in npm_packages:
            future_map[pool.submit(fetch_npm_versions, pkg, use_cache)] = ("npm", pkg)

        for future in concurrent.futures.as_completed(future_map):
            eco, pkg = future_map[future]
            try:
                value = future.result()
            except Exception as exc:  # noqa: BLE001
                value = exc
            if eco == "cargo":
                cargo_cache[pkg] = value
            else:
                npm_cache[pkg] = value

    results: list[CheckResult] = []
    for dep in deps:
        if dep.ecosystem == "cargo":
            cached = cargo_cache.get(dep.package)
            if isinstance(cached, Exception):
                results.append(
                    CheckResult(dep=dep, status="error", error=str(cached))
                )
            elif cached is None:
                results.append(
                    CheckResult(dep=dep, status="error", error="missing lookup result")
                )
            else:
                results.append(evaluate_cargo_dep(dep, cached))
        else:
            cached = npm_cache.get(dep.package)
            if isinstance(cached, Exception):
                results.append(
                    CheckResult(dep=dep, status="error", error=str(cached))
                )
            elif cached is None:
                results.append(
                    CheckResult(dep=dep, status="error", error="missing lookup result")
                )
            else:
                latest_tag, versions = cached
                results.append(evaluate_npm_dep(dep, latest_tag, versions))

    return results


def render_table(results: list[CheckResult], show_all: bool) -> str:
    rows = [r for r in results if show_all or r.status != "up-to-date"]
    if not rows:
        return "All dependencies are up to date."

    headers = ("Manifest", "Dependency", "Declared", "Locked", "Latest", "Status")
    table_rows: list[tuple[str, str, str, str, str, str]] = []
    for r in rows:
        manifest_str = r.dep.manifest.as_posix()
        name = (
            f"{r.dep.key} ({r.dep.package})"
            if r.dep.key != r.dep.package
            else r.dep.key
        )
        locked = r.dep.locked or "-"
        latest = r.latest or "-"
        status = f"error: {r.error}" if r.status == "error" else r.status
        table_rows.append((manifest_str, name, r.dep.req, locked, latest, status))

    widths = [
        max(len(headers[i]), *(len(row[i]) for row in table_rows))
        for i in range(len(headers))
    ]
    sep = "  "
    lines = [
        sep.join(headers[i].ljust(widths[i]) for i in range(len(headers))),
        sep.join("-" * widths[i] for i in range(len(headers))),
    ]
    for row in table_rows:
        lines.append(sep.join(row[i].ljust(widths[i]) for i in range(len(headers))))

    outdated_count = sum(1 for r in results if r.needs_upgrade)
    error_count = sum(1 for r in results if r.status == "error")
    lines.append("")
    lines.append(
        f"Checked {len(results)} dependency(ies): "
        f"{outdated_count} outdated, {error_count} error(s)."
    )
    return "\n".join(lines)


def render_markdown(results: list[CheckResult], show_all: bool) -> str:
    rows = [r for r in results if show_all or r.status != "up-to-date"]
    if not rows:
        return "All dependencies are up to date."

    lines = [
        "| Manifest | Dependency | Declared | Locked | Latest | Status |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for r in rows:
        name = (
            f"`{r.dep.key}` (`{r.dep.package}`)"
            if r.dep.key != r.dep.package
            else f"`{r.dep.key}`"
        )
        status = f"error: {r.error}" if r.status == "error" else r.status
        lines.append(
            f"| `{r.dep.manifest.as_posix()}` | {name} | `{r.dep.req}` | "
            f"`{r.dep.locked or '-'}` | `{r.latest or '-'}` | {status} |"
        )
    return "\n".join(lines)


def render_json(results: list[CheckResult], show_all: bool) -> str:
    rows = [r for r in results if show_all or r.status != "up-to-date"]
    payload = [
        {
            "ecosystem": r.dep.ecosystem,
            "manifest": r.dep.manifest.as_posix(),
            "section": r.dep.section,
            "key": r.dep.key,
            "package": r.dep.package,
            "declared": r.dep.req,
            "locked": r.dep.locked,
            "compat": r.compat,
            "latest": r.latest,
            "new_req": r.new_req,
            "yanked": r.yanked,
            "status": r.status,
            "error": r.error,
        }
        for r in rows
    ]
    return json.dumps(payload, indent=2)


def normalize_toml_header(header: str) -> str:
    # Normalize target.'cfg(...)'.dependencies -> target.cfg(...).dependencies
    # so it matches the section name built from tomllib keys.
    parts: list[str] = []
    current: list[str] = []
    quote: str | None = None
    for ch in header.strip():
        if quote is not None:
            if ch == quote:
                quote = None
            else:
                current.append(ch)
        elif ch in ("'", '"'):
            quote = ch
        elif ch == ".":
            parts.append("".join(current).strip())
            current = []
        else:
            current.append(ch)
    if current:
        parts.append("".join(current).strip())
    return ".".join(parts)


def rewrite_toml_versions(
    content: str, updates: list[tuple[str, str, str, str]]
) -> str:
    """Apply surgical version replacements inside TOML dependency sections.

    `updates` is a list of `(section, key, old_req, new_req)`.
    """
    pending: dict[tuple[str, str], tuple[str, str]] = {
        (section, key): (old_req, new_req) for section, key, old_req, new_req in updates
    }
    if not pending:
        return content

    lines = content.splitlines(keepends=True)
    current_section = ""
    out: list[str] = []

    for line in lines:
        header_match = TOML_SECTION_RE.match(line)
        if header_match:
            current_section = normalize_toml_header(header_match.group("header"))
            out.append(line)
            continue

        updated_line = line
        for (section, key), (old_req, new_req) in list(pending.items()):
            if section != current_section:
                continue
            key_pattern = rf'^(?P<lead>\s*(?:"{re.escape(key)}"|\'{re.escape(key)}\'|{re.escape(key)})\s*=\s*)'
            # Form 1: dep = "old_req"
            str_re = re.compile(
                key_pattern + rf'(?P<q>["\']){re.escape(old_req)}(?P=q)'
            )
            match = str_re.match(updated_line)
            if match:
                updated_line = (
                    updated_line[: match.start("q")]
                    + match.group("q")
                    + new_req
                    + match.group("q")
                    + updated_line[match.end() :]
                )
                del pending[(section, key)]
                break

            # Form 2: dep = { ... version = "old_req" ... }
            inline_re = re.compile(
                key_pattern
                + r"\{[^\n]*?\bversion\s*=\s*(?P<q>[\"'])"
                + re.escape(old_req)
                + r"(?P=q)"
            )
            match = inline_re.search(updated_line)
            if match:
                ver_start = match.start("q")
                ver_end = match.end()
                updated_line = (
                    updated_line[:ver_start]
                    + match.group("q")
                    + new_req
                    + match.group("q")
                    + updated_line[ver_end:]
                )
                del pending[(section, key)]
                break

        out.append(updated_line)

    if pending:
        missing = ", ".join(f"[{sec}] {key}" for sec, key in sorted(pending))
        raise RuntimeError(f"failed to locate TOML dependency entries: {missing}")

    result = "".join(out)
    # Verify syntax stays valid before returning.
    tomllib.loads(result)
    return result


def rewrite_package_json_versions(
    content: str, updates: list[tuple[str, str, str, str]]
) -> str:
    """Apply surgical version replacements inside package.json dependency blocks."""
    pending: dict[tuple[str, str], tuple[str, str]] = {
        (section, key): (old_req, new_req) for section, key, old_req, new_req in updates
    }
    if not pending:
        return content

    lines = content.splitlines(keepends=True)
    current_section: str | None = None
    out: list[str] = []

    for line in lines:
        stripped = line.strip()
        if stripped.startswith('"dependencies"') and "{" in stripped:
            current_section = "dependencies"
            out.append(line)
            continue
        if stripped.startswith('"devDependencies"') and "{" in stripped:
            current_section = "devDependencies"
            out.append(line)
            continue
        if current_section is not None and stripped.startswith("}"):
            current_section = None
            out.append(line)
            continue

        updated_line = line
        if current_section is not None:
            for (section, key), (old_req, new_req) in list(pending.items()):
                if section != current_section:
                    continue
                entry_re = re.compile(
                    rf'^(?P<prefix>\s*"{re.escape(key)}"\s*:\s*")'
                    + re.escape(old_req)
                    + r'(?P<suffix>")'
                )
                match = entry_re.match(updated_line)
                if match:
                    updated_line = (
                        match.group("prefix")
                        + new_req
                        + match.group("suffix")
                        + updated_line[match.end() :]
                    )
                    del pending[(section, key)]
                    break
        out.append(updated_line)

    if pending:
        missing = ", ".join(f"{sec}.{key}" for sec, key in sorted(pending))
        raise RuntimeError(f"failed to locate package.json entries: {missing}")

    result = "".join(out)
    json.loads(result)
    return result


def apply_upgrades(root: Path, results: list[CheckResult]) -> int:
    to_upgrade = [r for r in results if r.needs_upgrade]
    if not to_upgrade:
        return 0

    toml_updates: dict[Path, list[tuple[str, str, str, str]]] = {}
    npm_updates: dict[Path, list[tuple[str, str, str, str]]] = {}
    cargo_compat_deps: list[CheckResult] = []
    cargo_manifest_changed = False
    npm_changed = False

    for r in to_upgrade:
        if r.dep.ecosystem == "cargo":
            if r.new_req and r.new_req != r.dep.req:
                toml_updates.setdefault(r.dep.manifest, []).append(
                    (r.dep.section, r.dep.key, r.dep.req, r.new_req)
                )
                cargo_manifest_changed = True
            else:
                cargo_compat_deps.append(r)
        else:
            npm_changed = True
            if r.new_req and r.new_req != r.dep.req:
                npm_updates.setdefault(r.dep.manifest, []).append(
                    (r.dep.section, r.dep.key, r.dep.req, r.new_req)
                )

    for rel_path, updates in sorted(toml_updates.items()):
        full_path = root / rel_path
        # Read and write raw UTF-8 bytes so original LF/CRLF line endings are
        # preserved on Windows instead of translating newlines to os.linesep.
        original = full_path.read_bytes().decode("utf-8")
        rewritten = rewrite_toml_versions(original, updates)
        full_path.write_bytes(rewritten.encode("utf-8"))
        print(f"Updated {rel_path.as_posix()} ({len(updates)} entry(ies))")

    for rel_path, updates in sorted(npm_updates.items()):
        full_path = root / rel_path
        original = full_path.read_bytes().decode("utf-8")
        rewritten = rewrite_package_json_versions(original, updates)
        full_path.write_bytes(rewritten.encode("utf-8"))
        print(f"Updated {rel_path.as_posix()} ({len(updates)} entry(ies))")

    exit_code = 0

    if cargo_manifest_changed:
        # Resolve updated version requirements in Cargo.lock without touching
        # unrelated crates or git dependency revisions.
        print("Running: cargo metadata --format-version=1 (refreshing Cargo.lock)")
        proc = subprocess.run(
            ["cargo", "metadata", "--format-version=1"],
            cwd=root,
            stdout=subprocess.DEVNULL,
            check=False,
        )
        if proc.returncode != 0:
            sys.stderr.write(
                "check-deps: cargo metadata failed; inspect Cargo.toml and Cargo.lock\n"
            )
            exit_code = 1

    if cargo_compat_deps and exit_code == 0:
        # Re-read Cargo.lock so packages already updated by `cargo metadata`
        # are skipped instead of passing stale `@<old_version>` specs.
        refreshed_lock = load_cargo_lock(root) if cargo_manifest_changed else None
        cargo_compat_specs: set[str] = set()
        for r in cargo_compat_deps:
            locked = (
                pick_locked_cargo_version(refreshed_lock, r.dep.package, r.dep.req)
                if refreshed_lock is not None
                else r.dep.locked
            )
            if locked and r.latest:
                locked_ver = parse_semver(locked)
                latest_ver = parse_semver(r.latest)
                if locked_ver and latest_ver and locked_ver >= latest_ver:
                    continue
            spec = f"{r.dep.package}@{locked}" if locked else r.dep.package
            cargo_compat_specs.add(spec)

        if cargo_compat_specs:
            # Update only the registry crates that stay within their existing
            # requirement so git dependencies keep their pinned revisions.
            cmd = ["cargo", "update"]
            for spec in sorted(cargo_compat_specs):
                cmd.extend(["-p", spec])
            print(f"Running: {' '.join(cmd)}")
            proc = subprocess.run(cmd, cwd=root, check=False)
            if proc.returncode != 0:
                sys.stderr.write(
                    "check-deps: cargo update failed; inspect Cargo.toml and Cargo.lock\n"
                )
                exit_code = 1

    if npm_changed:
        pnpm = shutil.which("pnpm") or (
            shutil.which("pnpm.cmd") if os.name == "nt" else None
        )
        if pnpm is None:
            sys.stderr.write(
                "check-deps: pnpm not found on PATH; run `pnpm install` in web/ manually\n"
            )
            exit_code = 1
        else:
            cmd = [pnpm, "install"]
            print(f"Running in web/: {' '.join(cmd)}")
            proc = subprocess.run(cmd, cwd=root / "web", check=False)
            if proc.returncode != 0:
                sys.stderr.write(
                    "check-deps: pnpm install failed; inspect web/package.json\n"
                )
                exit_code = 1

    return exit_code


def prompt_confirm() -> bool:
    if not sys.stdin.isatty():
        return False
    try:
        answer = input("Upgrade all outdated dependencies? [Yes/No] (default: No): ")
    except EOFError:
        return False
    return answer.strip().lower() == "yes"


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Check Cargo.toml and web/package.json dependencies against latest "
            "published versions and optionally upgrade them."
        )
    )
    parser.add_argument(
        "--scope",
        choices=("all", "cargo", "web"),
        default="all",
        help="Dependency ecosystems to check (default: all).",
    )
    parser.add_argument(
        "--format",
        choices=("table", "markdown", "json"),
        default="table",
        help="Output format (default: table).",
    )
    parser.add_argument(
        "--all",
        action="store_true",
        help="Include up-to-date dependencies in the output.",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Read-only check; do not prompt to upgrade.",
    )
    parser.add_argument(
        "--yes",
        action="store_true",
        help="Upgrade all outdated dependencies without prompting.",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=12,
        help="Maximum concurrent registry requests (default: 12).",
    )
    parser.add_argument(
        "--no-cache",
        action="store_true",
        help="Bypass the local ETag HTTP cache.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    configure_stdio()
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.check and args.yes:
        sys.stderr.write("check-deps: --check and --yes cannot be combined\n")
        return 2

    root = find_repo_root()
    deps: list[Dependency] = []
    if args.scope in ("all", "cargo"):
        deps.extend(collect_cargo_dependencies(root))
    if args.scope in ("all", "web"):
        deps.extend(collect_npm_dependencies(root))

    results = check_all(deps, jobs=args.jobs, use_cache=not args.no_cache)

    if args.format == "table":
        print(render_table(results, show_all=args.all))
    elif args.format == "markdown":
        print(render_markdown(results, show_all=args.all))
    else:
        print(render_json(results, show_all=args.all))

    outdated = [r for r in results if r.needs_upgrade]
    if not outdated or args.check:
        return 0

    if args.yes:
        return apply_upgrades(root, results)

    if args.format == "json":
        return 0

    if prompt_confirm():
        return apply_upgrades(root, results)

    print("Skipped upgrade.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
