#!/usr/bin/env python3
"""Zero-dependency sensitive information scanner for pre-commit and commit-msg hooks."""

from __future__ import annotations

import getpass
import os
import re
import socket
import subprocess
import sys
from collections.abc import Callable, Iterable, Sequence
from dataclasses import dataclass
from pathlib import Path

MAX_DECODE_LINE_LENGTH = 16384

LOCKFILE_NAMES = frozenset(
    {
        "pnpm-lock.yaml",
        "package-lock.json",
        "yarn.lock",
        "Cargo.lock",
        "Package.resolved",
    }
)

BINARY_EXTENSIONS = frozenset(
    {
        ".a",
        ".dll",
        ".dylib",
        ".exe",
        ".gif",
        ".gz",
        ".icns",
        ".ico",
        ".jpeg",
        ".jpg",
        ".lib",
        ".node",
        ".otf",
        ".pdf",
        ".png",
        ".so",
        ".ttf",
        ".wasm",
        ".webp",
        ".woff",
        ".woff2",
        ".zip",
    }
)

ALLOWED_HOME_USERS = frozenset(
    {
        "alice",
        "app",
        "bob",
        "charlie",
        "codespace",
        "default",
        "demo",
        "dev",
        "example",
        "me",
        "node",
        "o",
        "public",
        "runner",
        "sample",
        "someone",
        "test",
        "u",
        "user",
        "vscode",
    }
)

GENERIC_MACHINE_NAMES = ALLOWED_HOME_USERS | frozenset(
    {
        "admin",
        "administrator",
        "build",
        "ci",
        "desktop",
        "github",
        "host",
        "laptop",
        "linux",
        "local",
        "localhost",
        "mac",
        "macbook",
        "root",
        "ubuntu",
        "windows",
        "workstation",
    }
)

ALLOWED_C_DRIVE_ROOTS = frozenset(
    {
        "app",
        "cache",
        "demo",
        "evil",
        "example",
        "from-env-list",
        "nodejs",
        "program",
        "programdata",
        "projects",
        "repo",
        "src",
        "temp",
        "tmp",
        "tools",
        "users",
        "windows",
        "work",
    }
)

ALLOWED_OTHER_DRIVE_ROOTS = frozenset(
    {
        "demo",
        "docs",
        "example",
        "other",
        "otherrepo",
        "projects",
        "repo",
        "temp",
        "test",
        "tmp",
        "windows",
        "work",
    }
)

GENERIC_REPO_PARENTS = frozenset(
    {
        "",
        "/",
        "/app",
        "/home",
        "/opt",
        "/projects",
        "/repo",
        "/src",
        "/tmp",
        "/users",
        "/var",
        "/work",
        "c:/projects",
        "c:/repo",
        "c:/temp",
        "c:/tmp",
        "c:/work",
    }
)


@dataclass(frozen=True)
class SensitiveFinding:
    rule: str
    file_path: str
    line: int
    redacted: str
    hint: str


@dataclass(frozen=True)
class TextEntry:
    file_path: str
    line: int
    text: str


@dataclass(frozen=True)
class CompiledRule:
    rule: str
    pattern: re.Pattern[str]
    hint: str
    predicate: Callable[[str], bool] | None = None


@dataclass(frozen=True)
class ScanContext:
    dynamic_rules: tuple[CompiledRule, ...] = ()
    deny_rules: tuple[CompiledRule, ...] = ()


@dataclass(frozen=True)
class SensitiveFileRule:
    name: str
    predicate: Callable[[str], bool]
    hint: str


DOTENV_RE = re.compile(r"(?:^|/)\.env(?:\.[^/]+)?$", re.IGNORECASE)
DOTENV_EXAMPLE_RE = re.compile(
    r"(?:^|/)\.env\.(?:example|sample|template)$", re.IGNORECASE
)
KEY_OR_CERT_RE = re.compile(
    r"\.(?:pem|key|p8|p12|pfx|mobileprovision|jks|keystore)$", re.IGNORECASE
)
SSH_KEY_RE = re.compile(
    r"(?:^|/)(?:id_rsa|id_dsa|id_ecdsa|id_ed25519)(?:\.pub)?$", re.IGNORECASE
)
LOCAL_SECRET_FILE_RE = re.compile(
    r"(?:^|/)(?:\.npmrc|\.netrc|\.pypirc|\.dev\.vars|Local\.xcconfig"
    r"|GoogleService-Info\.plist|google-services\.json)$",
    re.IGNORECASE,
)
LOCAL_SECRET_DIR_RE = re.compile(
    r"(?:^|/)(?:\.secrets|xcuserdata)(?:/|$)", re.IGNORECASE
)

SENSITIVE_FILE_RULES: tuple[SensitiveFileRule, ...] = (
    SensitiveFileRule(
        name="dotenv-file",
        predicate=lambda p: bool(DOTENV_RE.search(p))
        and not bool(DOTENV_EXAMPLE_RE.search(p)),
        hint="Keep environment files local and commit only .env.example templates.",
    ),
    SensitiveFileRule(
        name="key-or-certificate-file",
        predicate=lambda p: bool(KEY_OR_CERT_RE.search(p)),
        hint="Private keys, certificates, and provisioning profiles must not be committed.",
    ),
    SensitiveFileRule(
        name="ssh-key-file",
        predicate=lambda p: bool(SSH_KEY_RE.search(p)),
        hint="SSH key files must stay outside git history.",
    ),
    SensitiveFileRule(
        name="local-secret-config",
        predicate=lambda p: bool(LOCAL_SECRET_FILE_RE.search(p))
        or bool(LOCAL_SECRET_DIR_RE.search(p)),
        hint="Keep local signing configs, credentials, and secret files gitignored.",
    ),
)

CREDENTIAL_RULES: tuple[CompiledRule, ...] = (
    CompiledRule(
        rule="private-key",
        pattern=re.compile(r"-----BEGIN [A-Z0-9 ]+PRIVATE KEY(?: BLOCK)?-----"),
        hint="Remove private key material and load it from secrets or environment variables.",
    ),
    CompiledRule(
        rule="secret-token",
        pattern=re.compile(
            r"\b(?:"
            r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}"
            r"|github_pat_[A-Za-z0-9_]{30,}"
            r"|sk-ant-[A-Za-z0-9_-]{16,}"
            r"|sk-proj-[A-Za-z0-9_-]{16,}"
            r"|sk-[A-Za-z0-9]{24,}"
            r"|(?:AKIA|ASIA)[0-9A-Z]{16}"
            r"|AIza[0-9A-Za-z_-]{35}"
            r"|xox[baprs]-[0-9A-Za-z-]{10,}"
            r"|npm_[A-Za-z0-9]{30,}"
            r"|pypi-[A-Za-z0-9_-]{30,}"
            r"|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}"
            r"|[sr]k_live_[0-9A-Za-z]{20,}"
            r"|eyJ[A-Za-z0-9_-]{15,}\.eyJ[A-Za-z0-9_-]{15,}\.[A-Za-z0-9_-]{10,}"
            r")\b"
        ),
        hint="Replace credentials or tokens with short dummy placeholders.",
    ),
    CompiledRule(
        rule="url-credentials",
        pattern=re.compile(
            r"(?:https?|wss?|ftp|ssh)://[^\s'\"`<>/:@]+:[^\s'\"`<>/:@]+@[^\s'\"`<>]+"
        ),
        hint="Remove embedded username:password credentials from URLs.",
        predicate=lambda raw: "${" not in raw and "<" not in raw and ">" not in raw,
    ),
    CompiledRule(
        rule="cloudflare-id",
        pattern=re.compile(
            r"\b(?:account_id|zone_id|database_id|namespace_id)\s*[:=]\s*['\"][0-9a-f]{24,}['\"]",
            re.IGNORECASE,
        ),
        hint="Provide Cloudflare account or resource IDs via environment variables or CI vars.",
    ),
)

HOME_PATH_WIN_RE = re.compile(
    r"(?<![A-Za-z0-9_:])[A-Za-z]:(?:\\\\|\\|/)Users(?:\\\\|\\|/)([A-Za-z0-9._-]+)",
    re.IGNORECASE,
)
HOME_PATH_UNIX_RE = re.compile(
    r"(?<![A-Za-z0-9_])(?:/Users/|/home/)([A-Za-z0-9._-]+)"
)
WINDOWS_DRIVE_PATH_RE = re.compile(
    r"(?<![A-Za-z0-9_:])([A-Za-z]):(?:\\\\|\\|/(?!/))([A-Za-z0-9._\u4e00-\u9fff-]{2,})"
)
IPV4_RE = re.compile(
    r"(?<![0-9.])(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})(?![0-9.])"
)
HEX_TOKEN_RE = re.compile(r"\b[0-9a-fA-F]{24,}\b")
NON_IP_PREFIX_RE = re.compile(
    r"(?:oid\s+|§|\b(?:ver|version)\s*[:=]?\s*['\"]?|\bv)$", re.IGNORECASE
)
HUNK_ADDED_START_RE = re.compile(r"\+(\d+)(?:,(\d+))?")
ASCII_WORD_RE = re.compile(r"^[A-Za-z0-9_-]{3,}$")
DRIVE_ROOT_RE = re.compile(r"^[a-z]:$", re.IGNORECASE)
SCISSORS_PREFIX = "# ------------------------ >8"


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def normalize_slashes(path: str) -> str:
    return path.replace("\\", "/")


def unquote_git_path(raw_path: str) -> str:
    if not (raw_path.startswith('"') and raw_path.endswith('"')):
        return raw_path
    return raw_path[1:-1].replace('\\"', '"').replace("\\\\", "\\")


def redact_match(value: str) -> str:
    clean = re.sub(r"\s+", " ", value).strip()
    if len(clean) <= 10:
        return "****"
    return f"{clean[:4]}...{clean[-2:]}"


def should_scan_file_content(file_path: str) -> bool:
    normalized = normalize_slashes(file_path)
    if normalized.startswith("third_party/"):
        return False

    base = os.path.basename(normalized)
    if base in LOCKFILE_NAMES:
        return False

    ext = os.path.splitext(base)[1].lower()
    return ext not in BINARY_EXTENSIONS


def check_sensitive_file_paths(file_paths: Sequence[str]) -> list[SensitiveFinding]:
    findings: list[SensitiveFinding] = []
    for raw_path in file_paths:
        file_path = normalize_slashes(raw_path)
        for rule in SENSITIVE_FILE_RULES:
            if rule.predicate(file_path):
                findings.append(
                    SensitiveFinding(
                        rule=f"sensitive-file:{rule.name}",
                        file_path=file_path,
                        line=0,
                        redacted=file_path,
                        hint=rule.hint,
                    )
                )
                break
    return findings


def parse_staged_added_lines(diff_text: str) -> list[TextEntry]:
    entries: list[TextEntry] = []
    current_file: str | None = None
    current_line = 0

    for line in diff_text.splitlines():
        if line.startswith("+++ "):
            target = line[4:]
            if target == "/dev/null":
                current_file = None
                continue
            unquoted = unquote_git_path(target)
            current_file = unquoted[2:] if unquoted.startswith("b/") else unquoted
            continue

        if line.startswith("@@ "):
            match = HUNK_ADDED_START_RE.search(line)
            current_line = int(match.group(1)) if match else 0
            continue

        if current_file is None or not line.startswith("+") or line.startswith("+++ "):
            continue

        entries.append(
            TextEntry(file_path=current_file, line=current_line, text=line[1:])
        )
        current_line += 1

    return entries


def strip_commit_message_comments(raw_message: str) -> list[TextEntry]:
    entries: list[TextEntry] = []
    for lineno, line in enumerate(raw_message.splitlines(), start=1):
        if line.startswith(SCISSORS_PREFIX):
            break
        if line.startswith("#"):
            continue
        entries.append(TextEntry(file_path="COMMIT_EDITMSG", line=lineno, text=line))
    return entries


def _build_path_variants_regex(raw_path: str) -> re.Pattern[str] | None:
    normalized = normalize_slashes(raw_path).rstrip("/")
    segments = [part for part in normalized.split("/") if part]
    if not segments:
        return None

    has_leading_slash = normalized.startswith("/")
    sep = r"(?:\\\\|\\|/)"
    body = sep.join(re.escape(part) for part in segments)
    if has_leading_slash:
        prefix = rf"(?<![A-Za-z0-9_])/{body}"
    else:
        prefix = rf"(?<![A-Za-z0-9_:])" + body
    return re.compile(rf"{prefix}(?![A-Za-z0-9_])", re.IGNORECASE)


def _build_identifier_regex(term: str) -> re.Pattern[str]:
    return re.compile(
        rf"(?<![A-Za-z0-9]){re.escape(term)}(?![A-Za-z0-9])", re.IGNORECASE
    )


def compile_deny_terms(raw_lines: Iterable[str]) -> tuple[CompiledRule, ...]:
    rules: list[CompiledRule] = []
    for raw_line in raw_lines:
        trimmed = raw_line.strip()
        if not trimmed or trimmed.startswith("#"):
            continue

        if trimmed.startswith("re:"):
            expr = trimmed[3:].strip()
            if not expr:
                continue
            try:
                compiled = re.compile(expr, re.IGNORECASE)
            except re.error:
                # Ignore malformed regex entries so a typo in a local deny file
                # does not block git commands.
                continue
            rules.append(
                CompiledRule(
                    rule="local-deny-term",
                    pattern=compiled,
                    hint="Matches a custom pattern in your local sensitive-terms deny file.",
                )
            )
            continue

        looks_like_path = "/" in trimmed or "\\" in trimmed
        if looks_like_path:
            pattern = _build_path_variants_regex(trimmed) or re.compile(
                re.escape(trimmed), re.IGNORECASE
            )
        elif ASCII_WORD_RE.match(trimmed):
            pattern = _build_identifier_regex(trimmed)
        else:
            pattern = re.compile(re.escape(trimmed), re.IGNORECASE)

        rules.append(
            CompiledRule(
                rule="local-deny-term",
                pattern=pattern,
                hint="Matches an entry in your local sensitive-terms deny file.",
            )
        )

    return tuple(rules)


def build_dynamic_identity_rules(
    *,
    username: str = "",
    hostname: str = "",
    homedir: str = "",
    repo_root: str = "",
) -> tuple[CompiledRule, ...]:
    rules: list[CompiledRule] = []
    clean_user = username.strip()
    clean_host = hostname.strip()
    clean_home = homedir.strip()
    clean_repo = repo_root.strip()

    if len(clean_user) >= 3 and clean_user.lower() not in GENERIC_MACHINE_NAMES:
        rules.append(
            CompiledRule(
                rule="local-identity:username",
                pattern=_build_identifier_regex(clean_user),
                hint="Replace local OS username with a generic test placeholder such as alice or dev.",
            )
        )

    if len(clean_host) >= 4 and clean_host.lower() not in GENERIC_MACHINE_NAMES:
        rules.append(
            CompiledRule(
                rule="local-identity:hostname",
                pattern=_build_identifier_regex(clean_host),
                hint="Replace local machine hostname with a generic placeholder such as workstation.",
            )
        )

    if clean_home:
        home_regex = _build_path_variants_regex(clean_home)
        if home_regex is not None:
            rules.append(
                CompiledRule(
                    rule="local-identity:homedir",
                    pattern=home_regex,
                    hint="Replace local home directory path with a generic placeholder.",
                )
            )

    if clean_repo:
        normalized_repo = normalize_slashes(clean_repo).rstrip("/")
        parent = normalized_repo.rsplit("/", 1)[0] if "/" in normalized_repo else ""
        normalized_parent = parent.rstrip("/").lower()
        is_drive_root = bool(DRIVE_ROOT_RE.match(normalized_parent))
        if (
            parent
            and parent != normalized_repo
            and not is_drive_root
            and normalized_parent not in GENERIC_REPO_PARENTS
        ):
            parent_regex = _build_path_variants_regex(parent)
            if parent_regex is not None:
                rules.append(
                    CompiledRule(
                        rule="local-identity:repo-parent",
                        pattern=parent_regex,
                        hint="Replace local workspace root path with a generic path such as C:\\Projects\\Demo.",
                    )
                )

    return tuple(rules)


def is_allowed_ipv4(a: int, b: int, c: int) -> bool:
    if a in (0, 10, 127) or a >= 224:
        return True
    if a == 100 and 64 <= b <= 127:
        return True
    if a == 169 and b == 254:
        return True
    if a == 172 and 16 <= b <= 31:
        return True
    if a == 192 and b == 168:
        return True
    if a == 192 and b == 0 and c == 2:
        return True
    if a == 198 and b in (18, 19):
        return True
    if a == 198 and b == 51 and c == 100:
        return True
    return a == 203 and b == 0 and c == 113


def _prefixed_rule(prefix: str, rule: str) -> str:
    return f"{prefix}:{rule}" if prefix else rule


def _scan_credentials_and_dynamic_rules(
    text: str,
    rules: Sequence[CompiledRule],
    findings: list[SensitiveFinding],
    *,
    file_path: str,
    line: int,
    prefix: str,
) -> None:
    for rule_def in rules:
        for match in rule_def.pattern.finditer(text):
            raw = match.group(0)
            if rule_def.predicate is not None and not rule_def.predicate(raw):
                continue
            findings.append(
                SensitiveFinding(
                    rule=_prefixed_rule(prefix, rule_def.rule),
                    file_path=file_path,
                    line=line,
                    redacted=redact_match(raw),
                    hint=rule_def.hint,
                )
            )


def _scan_personal_paths(
    text: str,
    findings: list[SensitiveFinding],
    *,
    file_path: str,
    line: int,
    prefix: str,
) -> None:
    def push_hit(rule: str, raw: str, hint: str) -> None:
        findings.append(
            SensitiveFinding(
                rule=_prefixed_rule(prefix, rule),
                file_path=file_path,
                line=line,
                redacted=redact_match(raw),
                hint=hint,
            )
        )

    for match in HOME_PATH_WIN_RE.finditer(text):
        if match.group(1).lower() not in ALLOWED_HOME_USERS:
            push_hit(
                "personal-path:home-user",
                match.group(0),
                "Use a generic test username such as alice, dev, or test instead of a real user profile.",
            )

    for match in HOME_PATH_UNIX_RE.finditer(text):
        if match.group(1).lower() not in ALLOWED_HOME_USERS:
            push_hit(
                "personal-path:home-user",
                match.group(0),
                "Use a generic test username such as alice, dev, or test instead of a real user profile.",
            )

    for match in WINDOWS_DRIVE_PATH_RE.finditer(text):
        drive = match.group(1).lower()
        first_segment = match.group(2).lower()
        # Ellipsis placeholders like `C:/...` in comments are not real directory names.
        if not first_segment.strip("."):
            continue
        allowed_set = (
            ALLOWED_C_DRIVE_ROOTS if drive == "c" else ALLOWED_OTHER_DRIVE_ROOTS
        )
        if first_segment not in allowed_set:
            push_hit(
                "personal-path:windows-drive",
                match.group(0),
                "Replace local Windows directories with generic paths such as C:\\Projects\\Demo or D:\\projects\\demo.",
            )


def _scan_public_ips(
    text: str,
    findings: list[SensitiveFinding],
    *,
    file_path: str,
    line: int,
    prefix: str,
) -> None:
    if file_path.lower().endswith(".svg"):
        return

    for match in IPV4_RE.finditer(text):
        a, b, c, d = (int(group) for group in match.groups())
        if a > 255 or b > 255 or c > 255 or d > 255:
            continue

        before = text[max(0, match.start() - 24) : match.start()]
        if NON_IP_PREFIX_RE.search(before):
            continue

        if is_allowed_ipv4(a, b, c):
            continue

        findings.append(
            SensitiveFinding(
                rule=_prefixed_rule(prefix, "public-ip"),
                file_path=file_path,
                line=line,
                redacted=redact_match(match.group(0)),
                hint="Use RFC 5737 documentation IP ranges (192.0.2.x, 198.51.100.x, 203.0.113.x) instead of public IPs.",
            )
        )


def _try_decode_readable_hex(hex_str: str) -> str | None:
    if len(hex_str) % 2 != 0:
        return None
    try:
        decoded = bytes.fromhex(hex_str).decode("utf-8")
    except ValueError:
        return None

    if len(decoded) < 8:
        return None

    printable = sum(1 for ch in decoded if 32 <= ord(ch) < 127 or ord(ch) >= 160)
    if printable / len(decoded) < 0.85:
        return None
    return decoded


def _scan_text_unit(
    text: str,
    all_rules: Sequence[CompiledRule],
    findings: list[SensitiveFinding],
    *,
    file_path: str,
    line: int,
    prefix: str,
) -> None:
    _scan_credentials_and_dynamic_rules(
        text, all_rules, findings, file_path=file_path, line=line, prefix=prefix
    )
    _scan_personal_paths(text, findings, file_path=file_path, line=line, prefix=prefix)
    _scan_public_ips(text, findings, file_path=file_path, line=line, prefix=prefix)


def _dedupe_findings(findings: Sequence[SensitiveFinding]) -> list[SensitiveFinding]:
    seen: set[tuple[str, int, str, str]] = set()
    unique: list[SensitiveFinding] = []
    for item in findings:
        key = (item.file_path, item.line, item.rule, item.redacted)
        if key in seen:
            continue
        seen.add(key)
        unique.append(item)
    return unique


def scan_entries(
    entries: Sequence[TextEntry], context: ScanContext
) -> list[SensitiveFinding]:
    all_rules = (*CREDENTIAL_RULES, *context.dynamic_rules, *context.deny_rules)
    findings: list[SensitiveFinding] = []

    for entry in entries:
        _scan_text_unit(
            entry.text,
            all_rules,
            findings,
            file_path=entry.file_path,
            line=entry.line,
            prefix="",
        )

        if len(entry.text) > MAX_DECODE_LINE_LENGTH:
            continue

        for hex_match in HEX_TOKEN_RE.finditer(entry.text):
            decoded = _try_decode_readable_hex(hex_match.group(0))
            if decoded is None:
                continue
            _scan_text_unit(
                decoded,
                all_rules,
                findings,
                file_path=entry.file_path,
                line=entry.line,
                prefix="encoded-hex",
            )

    return _dedupe_findings(findings)


def _read_optional_lines(path: Path) -> list[str]:
    try:
        return path.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return []


def _run_git(args: Sequence[str]) -> bytes:
    proc = subprocess.run(
        ["git", *args],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if proc.returncode != 0:
        err = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(err or f"git exited with status {proc.returncode}")
    return proc.stdout


def load_runtime_context() -> ScanContext:
    try:
        username = getpass.getuser()
    except Exception:
        username = os.environ.get("USER") or os.environ.get("USERNAME") or ""

    homedir = str(Path.home())
    hostname = socket.gethostname()
    repo_root = ""
    git_common_dir: Path | None = None

    try:
        repo_root = (
            _run_git(["rev-parse", "--show-toplevel"])
            .decode("utf-8", errors="replace")
            .strip()
        )
        raw_common = (
            _run_git(["rev-parse", "--git-common-dir"])
            .decode("utf-8", errors="replace")
            .strip()
        )
        git_common_dir = (Path(repo_root) / raw_common).resolve()
    except RuntimeError:
        repo_root = os.getcwd()

    deny_paths: list[Path] = []
    if git_common_dir is not None:
        deny_paths.append(git_common_dir / "sensitive-terms.local")
    if homedir:
        config_dir = Path(homedir) / ".config"
        deny_paths.append(config_dir / "niumadev-git-deny.txt")
        deny_paths.append(config_dir / "niumaterm-git-deny.txt")

    deny_lines: list[str] = []
    for deny_path in deny_paths:
        deny_lines.extend(_read_optional_lines(deny_path))

    return ScanContext(
        dynamic_rules=build_dynamic_identity_rules(
            username=username,
            hostname=hostname,
            homedir=homedir,
            repo_root=repo_root,
        ),
        deny_rules=compile_deny_terms(deny_lines),
    )


def format_findings_report(
    mode_label: str, findings: Sequence[SensitiveFinding]
) -> str:
    lines = [f"sensitive information check failed ({mode_label}):", ""]
    for item in findings:
        location = f"{item.file_path}:{item.line}" if item.line > 0 else item.file_path
        lines.append(f"  [{item.rule}] {location} ({item.redacted})")
        lines.append(f"    -> {item.hint}")

    lines.append("")
    lines.append(
        "Tip: You can add machine-specific deny terms (one per line) to "
        ".git/sensitive-terms.local or ~/.config/niumadev-git-deny.txt."
    )
    lines.append("")
    return "\n".join(lines)


def run_staged_mode() -> int:
    context = load_runtime_context()
    raw_names = _run_git(
        ["diff", "--cached", "--name-only", "-z", "--diff-filter=ACMR"]
    ).decode("utf-8", errors="replace")
    staged_files = [entry for entry in raw_names.split("\0") if entry]

    file_findings = check_sensitive_file_paths(staged_files)
    diff_text = _run_git(
        [
            "-c",
            "core.quotePath=false",
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-color",
            "--diff-filter=ACMR",
            "-U0",
        ]
    ).decode("utf-8", errors="replace")
    added_entries = [
        entry
        for entry in parse_staged_added_lines(diff_text)
        if should_scan_file_content(entry.file_path)
    ]

    findings = [*file_findings, *scan_entries(added_entries, context)]
    if findings:
        sys.stderr.write(format_findings_report("pre-commit", findings))
        return 1
    return 0


def run_commit_msg_mode(msg_file: str) -> int:
    context = load_runtime_context()
    raw_message = Path(msg_file).read_text(encoding="utf-8", errors="replace")
    entries = strip_commit_message_comments(raw_message)
    findings = scan_entries(entries, context)
    if findings:
        sys.stderr.write(format_findings_report("commit-msg", findings))
        return 1
    return 0


def run_all_mode() -> int:
    context = load_runtime_context()
    raw_names = _run_git(["ls-files", "-z"]).decode("utf-8", errors="replace")
    tracked_files = [entry for entry in raw_names.split("\0") if entry]
    repo_root = Path(
        _run_git(["rev-parse", "--show-toplevel"])
        .decode("utf-8", errors="replace")
        .strip()
    )

    file_findings = check_sensitive_file_paths(tracked_files)
    entries: list[TextEntry] = []
    for rel_path in tracked_files:
        if not should_scan_file_content(rel_path):
            continue
        full_path = repo_root / rel_path
        if not full_path.is_file():
            continue
        data = full_path.read_bytes()
        # Skip binary files lacking a recognized extension before UTF-8 decoding.
        if b"\0" in data[:8192]:
            continue
        text = data.decode("utf-8", errors="replace")
        for lineno, line in enumerate(text.splitlines(), start=1):
            entries.append(TextEntry(file_path=rel_path, line=lineno, text=line))

    findings = [*file_findings, *scan_entries(entries, context)]
    if findings:
        sys.stderr.write(format_findings_report("all-tracked", findings))
        return 1
    return 0


def main(argv: Sequence[str]) -> int:
    configure_stdio()
    if len(argv) >= 2 and argv[1] == "--staged":
        try:
            return run_staged_mode()
        except RuntimeError as exc:
            sys.stderr.write(f"sensitive-info: {exc}\n")
            return 1

    if len(argv) >= 3 and argv[1] == "--commit-msg" and argv[2]:
        try:
            return run_commit_msg_mode(argv[2])
        except (OSError, RuntimeError) as exc:
            sys.stderr.write(f"sensitive-info: {exc}\n")
            return 1

    if len(argv) >= 2 and argv[1] == "--all":
        try:
            return run_all_mode()
        except (OSError, RuntimeError) as exc:
            sys.stderr.write(f"sensitive-info: {exc}\n")
            return 1

    sys.stderr.write(
        "Usage: python3 tools/hooks/sensitive_info.py [--staged | --commit-msg <file> | --all]\n"
    )
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
