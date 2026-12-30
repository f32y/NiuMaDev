#!/usr/bin/env python3
"""Pre-commit checks migrated from legacy .githooks/pre-commit."""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
from collections.abc import Sequence

PROTECTED_PATHS_RE = re.compile(
    r"^(?:\.agents|\.claude|\.codex|openspec|spec|docs/adr|docs/agents|docs/superpowers)(?:/|$)"
)
# Vendored upstream crates, headers, and bindgen output keep upstream prose
# intact, so marker and comment-rationale checks skip these paths while still
# checking repository-authored crates under third_party.
GENERATED_PATHS_RE = re.compile(
    r"^third_party/(?:fancy-regex/|[^/]+/(?:prebuilt/|src/bindings\.rs$))"
)
CODE_FILE_RE = re.compile(
    r"(?:^|/)(?:Cargo\.(?:toml|lock)|build\.rs)$"
    r"|\.(?:rs|zig|c|cc|cpp|cxx|h|hh|hpp|hxx|m|mm|swift|py|sh|bash|zsh|ps1"
    r"|js|jsx|ts|tsx|css|scss|html|wgsl|hlsl|metal)$"
)
ISOLATED_THIRD_PARTY_PATHS = (
    "third_party/gpui",
    "third_party/gpui-(kit|component)",
)
# Words that collide with common identifiers or terminal concepts stay out of
# this list because whole words are matched in code as well as prose.
SLOP_MARKERS = (
    "ponytail",
    "seam",
    "fact",
    "parity",
    "envelope",
    "wire",
    "contract",
    "rather than",
    "which is what",
    "says nothing",
    "carries",
    "carried",
    "carrying",
    "lands",
    "landed",
    "landing",
    "travels",
    "travelled",
    "surfaced",
    "surfacing",
    "lifted",
    "hoisted",
    "funnels",
    "honest",
    "honestly",
    "worth",
    "ordinary",
    "actually",
    "deliberately",
    "intentionally",
    "explicitly",
    "vocabulary",
    "authoritative",
    "plumbing",
    "scaffolding",
    "load-bearing",
    "knobs?",
    "lockstep",
    "footprint",
    "belt-and-braces",
    "gate",
    "gating",
)
SLOP_MARKERS_EXPR = "|".join(SLOP_MARKERS)
SLOP_SINGLE_RE = re.compile(rf"(?:^|[^a-z0-9])(?:{SLOP_MARKERS_EXPR})(?:[^a-z0-9]|$)")
SLOP_PHRASES = tuple(marker for marker in SLOP_MARKERS if " " in marker)
SLOP_PHRASE_RE = re.compile(rf"(?:^| )(?:{'|'.join(SLOP_PHRASES)})(?: |$)")
# Files that define the banned list must spell those words verbatim.
WORD_LIST_FILE_RE = re.compile(
    r"^(?:\.githooks/pre-commit|tools/hooks/pre_commit\.py|AGENTS\.md)$"
)
LICENSE_FILE_RE = re.compile(r"(?:^|/)license(?:\.(?:md|txt|rst))?$")
CARGO_LOCK_RE = re.compile(r"(?:^|/)Cargo\.lock$")
CARGO_LOCK_NAME_RE = re.compile(r'^\+name = "[^"]+"\s*$')
CARGO_LOCK_DEP_RE = re.compile(r'^\+\s+"[^"]+",?\s*$')
RUST_EM_DASH_RE = re.compile(r"^[^:]*\.rs: .*//.*—")

ADDED_COMMENT_RE = re.compile(r"^\+\s*(?://|#|/\*|\*|<!--)")
INSTRUCTION_REF_RE = re.compile(
    r"(?:"
    r"ADR\s*[0-9]+"
    r"|Phase\s+[A-Z0-9]+"
    r"|tasks?[ .:#§-]+[0-9]+"
    r"|design\s+(?:§[0-9]+|D[0-9]+)"
    r"|CONTEXT\.md"
    r"|docs/adr"
    r"|tasks\.md"
    r"|patch\s+[0-9]{4}[-_][A-Za-z0-9_-]+"
    r"|(?:^|[\s(/,:;-])[DP][0-9]+(?:[./][0-9]+)*(?:[^A-Za-z0-9_]|$)"
    r"|[0-9]+\.[TA][0-9]+[a-z]?"
    r"|[0-9]+(?:\.[0-9]+)?-D[0-9]+"
    r"|(?:ADR|task|document|docs?|spec|design).{0,40}(?:require[sd]?|say[sd]?|mandate[sd]?)"
    r"|(?:ADR|任务|文档|规范|设计).{0,40}(?:要求|规定|指出|说明)"
    r")",
    re.IGNORECASE,
)

PERSONAL_XCODE_FILE_RE = re.compile(r"(?:^|/)(?:Local\.xcconfig$|xcuserdata/)")
XCODE_SIGNING_LINE_RE = re.compile(
    r': \s*"?(?:DEVELOPMENT_TEAM|PROVISIONING_PROFILE(?:_SPECIFIER)?)(?:\[[^\]]*\])?"?\s*=\s*"?[^"$;\s]'
    r'|: \s*"?CODE_SIGN_IDENTITY(?:\[[^\]]*\])?"?\s*=.*:'
)
CLIPPY_ERROR_RE = re.compile(r"(?:^|: )error(?:\[[^\]]*\])?:")
FIRST_PARTY_CLIPPY_ARGS = (
    "--",
    "-D",
    "clippy::absolute_paths",
    "-D",
    "clippy::complexity",
    "-D",
    "clippy::perf",
    "-D",
    "clippy::style",
)


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def run_cmd(
    cmd: Sequence[str],
    *,
    env: dict[str, str] | None = None,
    combine_stderr: bool = False,
) -> subprocess.CompletedProcess[bytes]:
    stderr_target = subprocess.STDOUT if combine_stderr else subprocess.PIPE
    return subprocess.run(
        cmd,
        stdout=subprocess.PIPE,
        stderr=stderr_target,
        env=env,
        check=False,
    )


def git_staged_names(
    diff_filter: str,
    *,
    no_renames: bool = False,
    pathspecs: Sequence[str] = (),
) -> list[str]:
    cmd = ["git", "diff", "--cached", "--name-only", "-z", f"--diff-filter={diff_filter}"]
    if no_renames:
        cmd.append("--no-renames")
    if pathspecs:
        cmd.append("--")
        cmd.extend(pathspecs)
    proc = run_cmd(cmd)
    if proc.returncode != 0:
        err = (proc.stderr or b"").decode("utf-8", errors="replace").strip()
        raise RuntimeError(err or f"git exited with status {proc.returncode}")
    raw = proc.stdout.decode("utf-8", errors="replace")
    return [entry for entry in raw.split("\0") if entry]


def git_staged_diff(
    diff_filter: str = "ACMR",
    pathspecs: Sequence[str] = (),
) -> list[str]:
    cmd = [
        "git",
        "-c",
        "core.quotePath=false",
        "diff",
        "--cached",
        "--no-ext-diff",
        "--no-color",
        f"--diff-filter={diff_filter}",
        "-U0",
    ]
    if pathspecs:
        cmd.append("--")
        cmd.extend(pathspecs)
    proc = run_cmd(cmd)
    if proc.returncode != 0:
        err = (proc.stderr or b"").decode("utf-8", errors="replace").strip()
        raise RuntimeError(err or f"git exited with status {proc.returncode}")
    text = proc.stdout.decode("utf-8", errors="replace")
    if text.endswith("\n"):
        text = text[:-1]
    if not text:
        return []
    return [line[:-1] if line.endswith("\r") else line for line in text.split("\n")]


def current_branch() -> str:
    proc = run_cmd(["git", "symbolic-ref", "--quiet", "--short", "HEAD"])
    if proc.returncode != 0:
        return ""
    return proc.stdout.decode("utf-8", errors="replace").strip()


def normalize_path(path: str) -> str:
    return path.replace("\\", "/")


def normalize_identifiers(text: str) -> str:
    out: list[str] = []
    prev = ""
    for ch in text:
        if "A" <= ch <= "Z" and ("a" <= prev <= "z" or "0" <= prev <= "9"):
            out.append(" ")
        out.append(ch)
        prev = ch
    return "".join(out).lower().replace("_", " ")


def check_ai_docs_separate() -> int:
    staged_files = git_staged_names("ACMRD")
    protected_files = [f for f in staged_files if PROTECTED_PATHS_RE.search(f)]
    code_files = [
        f
        for f in staged_files
        if not PROTECTED_PATHS_RE.search(f) and CODE_FILE_RE.search(f)
    ]
    if not protected_files or not code_files:
        return 0

    protected_block = "\n".join(protected_files)
    code_block = "\n".join(code_files)
    sys.stderr.write(
        "pre-commit: AI docs must be committed separately\n\n"
        "Protected paths:\n"
        f"{protected_block}\n\n"
        "Code files:\n"
        f"{code_block}\n"
    )
    return 1


def check_third_party_separate() -> int:
    staged_files = git_staged_names("ACMRD")
    failed = 0
    for isolated_path in ISOLATED_THIRD_PARTY_PATHS:
        pattern = re.compile(rf"^{isolated_path}/")
        isolated_files = [f for f in staged_files if pattern.search(f)]
        other_files = [f for f in staged_files if not pattern.search(f)]
        if not isolated_files or not other_files:
            continue

        isolated_block = "\n".join(isolated_files)
        other_block = "\n".join(other_files)
        sys.stderr.write(
            f"pre-commit: {isolated_path} must be committed separately\n\n"
            f"Files under {isolated_path}:\n"
            f"{isolated_block}\n\n"
            "Other staged files:\n"
            f"{other_block}\n"
        )
        failed = 1
    return failed


def check_protected_paths_on_main() -> int:
    if current_branch() != "main":
        return 0
    staged_files = git_staged_names("ACMRD")
    protected_files = [f for f in staged_files if PROTECTED_PATHS_RE.search(f)]
    if not protected_files:
        return 0

    protected_block = "\n".join(protected_files)
    sys.stderr.write(
        "pre-commit: refusing protected-path commit on main\n\n"
        f"{protected_block}\n"
    )
    return 1


def check_no_ai_slop_marker() -> int:
    diff_lines = git_staged_diff("ACMR")
    added_records: list[str] = []
    current_file = ""
    skip_file = True

    for line in diff_lines:
        if line.startswith("+++ b/"):
            current_file = line[6:]
            vendored = bool(GENERATED_PATHS_RE.search(current_file))
            license_file = bool(LICENSE_FILE_RE.search(current_file.lower()))
            word_list = bool(WORD_LIST_FILE_RE.search(current_file))
            skip_file = vendored or license_file or word_list
            added_records.append("@@")
            continue
        if line.startswith("+++ "):
            current_file = ""
            skip_file = True
            added_records.append("@@")
            continue
        # A hunk break ends the run of lines a wrapped phrase may span.
        if line.startswith("@@"):
            added_records.append("@@")
            continue
        if not skip_file and line.startswith("+"):
            # Cargo.lock package and dependency names use upstream metadata.
            if CARGO_LOCK_RE.search(current_file) and (
                CARGO_LOCK_NAME_RE.match(line) or CARGO_LOCK_DEP_RE.match(line)
            ):
                added_records.append("@@")
                continue
            added_records.append(f"{current_file}: {line}")

    slop_matches: list[str] = []
    dash_matches: list[str] = []
    tail = ""
    tail_line = ""

    for record in added_records:
        if record == "@@":
            tail = ""
            tail_line = ""
            continue

        if RUST_EM_DASH_RE.search(record):
            dash_matches.append(record)

        text = normalize_identifiers(record)
        marker_idx = text.find(": +")
        body = text[marker_idx + 3 :] if marker_idx != -1 else text
        body = re.sub(r"[^a-z0-9-]+", " ", body).strip()
        words = body.split() if body else []
        head = " ".join(words[:2])

        if SLOP_SINGLE_RE.search(text):
            slop_matches.append(record)
        elif tail and head and SLOP_PHRASE_RE.search(f"{tail} {head}"):
            slop_matches.append(tail_line)
            slop_matches.append(record)

        tail = " ".join(words[-2:]) if words else ""
        tail_line = record

    if not slop_matches and not dash_matches:
        return 0

    parts = [
        f"pre-commit: refusing to commit AI slop containing '{SLOP_MARKERS_EXPR}'",
        "or an em dash in a Rust comment",
        "",
    ]
    if slop_matches:
        parts.append("\n".join(slop_matches))
    if dash_matches:
        parts.append("\n".join(dash_matches))
    sys.stderr.write("\n".join(parts) + "\n")
    return 1


def check_comment_rationale() -> int:
    diff_lines = git_staged_diff("ACMR")
    comment_lines: list[str] = []
    current_file = ""
    is_code = False

    for line in diff_lines:
        if line.startswith("+++ b/"):
            current_file = line[6:]
            is_code = (
                not PROTECTED_PATHS_RE.search(current_file)
                and not GENERATED_PATHS_RE.search(current_file)
                and bool(CODE_FILE_RE.search(current_file))
            )
            continue
        if line.startswith("+++ "):
            current_file = ""
            is_code = False
            continue
        if is_code and ADDED_COMMENT_RE.match(line):
            comment_lines.append(f"{current_file}: {line}")

    if not comment_lines:
        return 0

    offending = [line for line in comment_lines if INSTRUCTION_REF_RE.search(line)]
    if not offending:
        return 0

    offending_block = "\n".join(offending)
    sys.stderr.write(
        "pre-commit: comments must explain technical rationale, not implementation instructions\n\n"
        "Replace ADR/task/phase/document identifiers with the actual constraint, invariant,\n"
        "tradeoff, compatibility concern, or failure mode. External protocol/API references\n"
        "are allowed when the comment remains understandable without opening the reference.\n\n"
        f"{offending_block}\n"
    )
    return 1


def check_no_xcode_signing_identity() -> int:
    # A team ID, provisioning profile, or named certificate ties the Xcode
    # project to one developer account. Build-setting expansions like
    # $(NMD_DEVELOPMENT_TEAM) and file deletions remain allowed.
    staged_acmr = git_staged_names("ACMR")
    personal_files = [f for f in staged_acmr if PERSONAL_XCODE_FILE_RE.search(f)]

    diff_lines = git_staged_diff("ACMR", ("*.pbxproj", "*.xcconfig"))
    signing_lines: list[str] = []
    current_file = ""
    for line in diff_lines:
        if line.startswith("+++ b/"):
            current_file = line[6:]
            continue
        if line.startswith("+++ "):
            current_file = ""
            continue
        if current_file and line.startswith("+"):
            candidate = f"{current_file}: {line[1:]}"
            if XCODE_SIGNING_LINE_RE.search(candidate):
                signing_lines.append(candidate)

    if not personal_files and not signing_lines:
        return 0

    parts = [
        "pre-commit: refusing to commit a personal Xcode signing identity",
        "",
        "Set the team and bundle ID in mobile/ios/Config/Local.xcconfig (gitignored) or",
        "the NMD_DEVELOPMENT_TEAM and NMD_BUNDLE_ID environment variables, and leave the",
        "team unset in Xcode's Signing & Capabilities tab.",
        "",
    ]
    if personal_files:
        parts.append("\n".join(personal_files))
    if signing_lines:
        parts.append("\n".join(signing_lines))
    sys.stderr.write("\n".join(parts) + "\n")
    return 1


def check_readability() -> int:
    readability_files = git_staged_names(
        "ACM",
        no_renames=True,
        pathspecs=(
            ":(glob)crates/**/*.rs",
            ":(glob)crates/**/Cargo.toml",
            ":(glob)mobile/ios/**/*.swift",
        ),
    )
    if not readability_files:
        return 0

    proc = run_cmd(
        [
            "cargo",
            "run",
            "--quiet",
            "--locked",
            "--manifest-path",
            "tools/readability/Cargo.toml",
            "--",
            "--staged",
        ],
        combine_stderr=True,
    )
    if proc.returncode == 0:
        return 0

    output = proc.stdout.decode("utf-8", errors="replace").rstrip()
    sys.stderr.write(f"pre-commit: readability issues\n\n{output}\n\n")
    return 1


def run_clippy(target_dir: str, extra_args: Sequence[str]) -> int:
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = target_dir
    env["CARGO_INCREMENTAL"] = "0"
    proc = run_cmd(
        [
            "cargo",
            "clippy",
            "--all-targets",
            "--no-deps",
            "--quiet",
            "--message-format=short",
            *extra_args,
        ],
        env=env,
        combine_stderr=True,
    )
    if proc.returncode == 0:
        return 0

    output = proc.stdout.decode("utf-8", errors="replace").rstrip()
    error_lines = [
        line for line in output.splitlines() if CLIPPY_ERROR_RE.search(line)
    ]
    reported = "\n".join(error_lines) if error_lines else output
    sys.stderr.write(f"pre-commit: clippy errors\n\n{reported}\n\n")
    return 1


def check_clippy() -> int:
    rust_files = git_staged_names("ACMRD", pathspecs=("*.rs",))
    if not rust_files:
        return 0

    meta_proc = run_cmd(["cargo", "metadata", "--no-deps", "--format-version", "1"])
    if meta_proc.returncode != 0:
        sys.stderr.write("pre-commit: failed to read Cargo workspace metadata\n")
        return 1

    try:
        workspace = json.loads(meta_proc.stdout.decode("utf-8", errors="replace"))
        root = normalize_path(workspace["workspace_root"]).rstrip("/")
        member_ids = set(workspace["workspace_members"])
        packages: list[tuple[str, str]] = []
        for pkg in workspace["packages"]:
            if pkg["id"] in member_ids:
                manifest = normalize_path(pkg["manifest_path"])
                directory = re.sub(r"/Cargo\.toml$", "", manifest)
                packages.append((pkg["name"], directory))
    except (KeyError, TypeError, ValueError):
        sys.stderr.write("pre-commit: failed to classify changed workspace members\n")
        return 1

    matched_first_party: set[str] = set()
    matched_other: set[str] = set()
    crates_prefix = f"{root}/crates/"

    for rel_file in rust_files:
        full_path = f"{root}/{normalize_path(rel_file)}"
        candidates = [
            (name, directory)
            for name, directory in packages
            if full_path == directory or full_path.startswith(f"{directory}/")
        ]
        if not candidates:
            continue
        name, directory = max(candidates, key=lambda item: len(item[1]))
        if directory.startswith(crates_prefix):
            matched_first_party.add(name)
        else:
            matched_other.add(name)

    if not matched_first_party and not matched_other:
        return 0

    # Clippy runs in check mode and writes metadata-only artifacts that full
    # builds do not reuse. Isolating them in a nested directory keeps those
    # check artifacts disposable while preserving an existing CARGO_TARGET_DIR.
    top_proc = run_cmd(["git", "rev-parse", "--show-toplevel"])
    repo_root = (
        top_proc.stdout.decode("utf-8", errors="replace").strip()
        if top_proc.returncode == 0
        else os.getcwd()
    )
    base_target = os.environ.get("CARGO_TARGET_DIR") or os.path.join(repo_root, "target")
    clippy_target_dir = os.path.join(base_target, "pre-commit-check")

    failed = 0
    if matched_other:
        args: list[str] = []
        for package in sorted(matched_other):
            args.extend(("-p", package))
        if run_clippy(clippy_target_dir, args) != 0:
            failed = 1

    if matched_first_party:
        args = []
        for package in sorted(matched_first_party):
            args.extend(("-p", package))
        args.extend(FIRST_PARTY_CLIPPY_ARGS)
        if run_clippy(clippy_target_dir, args) != 0:
            failed = 1

    return failed


def run_cross_platform_check(
    *,
    native_sys_platform: str,
    script_name: str,
    check_name: str,
) -> int:
    if sys.platform == native_sys_platform:
        return 0

    top_proc = run_cmd(["git", "rev-parse", "--show-toplevel"])
    repo_root = (
        top_proc.stdout.decode("utf-8", errors="replace").strip()
        if top_proc.returncode == 0
        else os.getcwd()
    )
    script_path = os.path.join(repo_root, "scripts", script_name)
    proc = run_cmd(
        [
            sys.executable,
            script_path,
            "--staged",
            "--quiet",
            "--message-format=short",
        ],
        combine_stderr=True,
    )
    if proc.returncode == 0:
        return 0

    output = proc.stdout.decode("utf-8", errors="replace").rstrip()
    error_lines = [
        line for line in output.splitlines() if CLIPPY_ERROR_RE.search(line)
    ]
    reported = "\n".join(error_lines) if error_lines else output
    sys.stderr.write(f"pre-commit: {check_name} errors\n\n{reported}\n\n")
    return 1


def check_macos() -> int:
    return run_cross_platform_check(
        native_sys_platform="darwin",
        script_name="check-macos.py",
        check_name="macos-check",
    )


def check_windows() -> int:
    return run_cross_platform_check(
        native_sys_platform="win32",
        script_name="check-windows.py",
        check_name="windows-check",
    )


CHECKS = {
    "ai-docs-separate": check_ai_docs_separate,
    "third-party-separate": check_third_party_separate,
    "protected-paths-on-main": check_protected_paths_on_main,
    "no-ai-slop-marker": check_no_ai_slop_marker,
    "comment-rationale": check_comment_rationale,
    "no-xcode-signing-identity": check_no_xcode_signing_identity,
    "readability": check_readability,
    "clippy": check_clippy,
    "macos-check": check_macos,
    "windows-check": check_windows,
}


def main(argv: Sequence[str]) -> int:
    configure_stdio()
    if len(argv) != 2 or argv[1] not in CHECKS:
        valid = ", ".join(sorted(CHECKS))
        sys.stderr.write(f"usage: {argv[0]} <check>\nvalid checks: {valid}\n")
        return 2
    try:
        return CHECKS[argv[1]]()
    except RuntimeError as exc:
        sys.stderr.write(f"pre-commit: {exc}\n")
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
