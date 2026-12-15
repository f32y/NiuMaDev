#!/usr/bin/env python3
"""Manage relay access keys stored in a JSON map of username to hex key."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

KEY_BYTES = 32
HEX_KEY_RE = re.compile(r"^[0-9a-f]{64}$")
# Relay workers forward the authenticated username in the `x-relay-user` HTTP
# header, so usernames must stay restricted to header-safe ASCII characters.
USERNAME_RE = re.compile(r"^[A-Za-z0-9._@-]+$")
DEFAULT_WORKER_NAME = "nmd-relay"
ACCESS_KEYS_SECRET_NAME = "ACCESS_KEYS"
# Windows npm/pnpm `.cmd` shims pass `%*` through `cmd.exe`, which strips or
# splits embedded JSON double quotes; unwrapping the shim lets Python invoke
# Node directly via CreateProcessW with intact argv strings.
CMD_SHIM_TARGET_RE = re.compile(r'"%~?dp0%?[\\/]([^"]+)"\s+%\*', re.IGNORECASE)


def validate_username(username: str) -> str:
    cleaned = username.strip()
    if not cleaned or not USERNAME_RE.fullmatch(cleaned):
        raise ValueError(
            "username must be non-empty and use only ASCII letters, digits, '.', '_', '@', or '-'"
        )
    return cleaned


def generate_access_key() -> str:
    return secrets.token_hex(KEY_BYTES)


def load_key_map(path: Path, *, allow_missing: bool) -> dict[str, str]:
    if not path.exists():
        if allow_missing:
            return {}
        raise FileNotFoundError(f"key file does not exist: {path}")

    with path.open("r", encoding="utf-8") as handle:
        raw = json.load(handle)

    if not isinstance(raw, dict):
        raise ValueError(f"key file must contain a JSON object: {path}")

    key_map: dict[str, str] = {}
    for user, key in raw.items():
        if not isinstance(user, str) or not isinstance(key, str):
            raise ValueError(
                f"key file must map string usernames to string keys: {path}"
            )
        key_map[user] = key

    return key_map


def save_key_map(path: Path, key_map: dict[str, str]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    serialized = json.dumps(key_map, indent=2, ensure_ascii=False) + "\n"

    # Write into a sibling temp file and swap via os.replace so an interrupted
    # write cannot truncate an existing key file.
    fd, tmp_name = tempfile.mkstemp(
        dir=path.parent,
        prefix=f".{path.name}.",
        suffix=".tmp",
    )
    tmp_path = Path(tmp_name)
    try:
        if os.name != "nt":
            os.chmod(tmp_path, 0o600)
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(serialized)
        os.replace(tmp_path, path)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def list_users(path: Path) -> list[str]:
    key_map = load_key_map(path, allow_missing=False)
    return sorted(key_map.keys())


def add_user(path: Path, username: str) -> tuple[str, str]:
    cleaned = validate_username(username)
    key_map = load_key_map(path, allow_missing=True)
    if cleaned in key_map:
        raise ValueError(f"user already exists: {cleaned}")

    new_key = generate_access_key()
    key_map[cleaned] = new_key
    save_key_map(path, key_map)
    return cleaned, new_key


def remove_user(path: Path, username: str) -> str:
    cleaned = username.strip()
    if not cleaned:
        raise ValueError("username must not be empty")

    key_map = load_key_map(path, allow_missing=False)
    if cleaned not in key_map:
        raise KeyError(f"user not found: {cleaned}")

    del key_map[cleaned]
    save_key_map(path, key_map)
    return cleaned


def hash_access_keys(key_map: dict[str, str]) -> dict[str, str]:
    hashed: dict[str, str] = {}
    for user, raw_key in sorted(key_map.items()):
        if not raw_key:
            raise ValueError(f"empty access key for user: {user}")
        digest = hashlib.sha256(raw_key.encode("utf-8")).hexdigest()
        hashed[user] = digest
    return hashed


def resolve_cf_command() -> list[str]:
    cf_bin = shutil.which("cf")
    if cf_bin is None:
        repo_root = Path(__file__).resolve().parent.parent
        local_name = "cf.CMD" if os.name == "nt" else "cf"
        local_candidate = (
            repo_root / "infra" / "cloudflare" / "relay" / "node_modules" / ".bin" / local_name
        )
        if local_candidate.is_file():
            cf_bin = str(local_candidate)

    if cf_bin is None:
        raise RuntimeError("cf CLI not found on PATH")

    cf_path = Path(cf_bin)
    if os.name == "nt" and cf_path.suffix.lower() in {".cmd", ".bat"}:
        shim_text = cf_path.read_text(encoding="utf-8", errors="replace")
        match = CMD_SHIM_TARGET_RE.search(shim_text)
        if match is not None:
            script_path = (cf_path.parent / match.group(1)).resolve()
            if script_path.is_file():
                sibling_node = cf_path.parent / "node.exe"
                node_bin = (
                    str(sibling_node) if sibling_node.is_file() else shutil.which("node")
                )
                if node_bin:
                    return [node_bin, str(script_path)]

    return [cf_bin]


def apply_access_keys(path: Path, *, worker: str = DEFAULT_WORKER_NAME) -> int:
    key_map = load_key_map(path, allow_missing=False)
    hashed = hash_access_keys(key_map)
    payload = json.dumps(hashed, separators=(",", ":"), ensure_ascii=False)

    cmd = [
        *resolve_cf_command(),
        "workers",
        "secrets",
        "update",
        ACCESS_KEYS_SECRET_NAME,
        "--worker",
        worker,
        "--type",
        "secret_text",
        "--text",
        payload,
    ]
    result = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if result.returncode != 0:
        detail = (result.stderr or result.stdout).strip()
        raise RuntimeError(
            f"cf workers secrets update failed (exit {result.returncode}): {detail}"
            if detail
            else f"cf workers secrets update failed (exit {result.returncode})"
        )

    return len(hashed)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="List, add, remove, or upload relay access keys in a JSON file.",
    )
    parser.add_argument(
        "--file",
        required=True,
        type=Path,
        help="Path to the access key JSON file",
    )

    actions = parser.add_mutually_exclusive_group()
    actions.add_argument(
        "--list",
        action="store_true",
        help="List all usernames without printing keys",
    )
    actions.add_argument(
        "--add",
        metavar="USER_NAME",
        help="Add a user with a randomly generated 64-char hex access key",
    )
    actions.add_argument(
        "--remove",
        metavar="USER_NAME",
        help="Remove the specified user",
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        help="Hash keys with SHA-256 and upload ACCESS_KEYS via CF CLI after other actions",
    )
    parser.add_argument(
        "--export-hashed",
        metavar="OUT_PATH",
        type=Path,
        help="Write SHA-256 hashed ACCESS_KEYS JSON to OUT_PATH (for self-hosted VPS relay ACCESS_KEYS_FILE)",
    )
    return parser


def export_hashed_access_keys(source_path: Path, out_path: Path) -> int:
    key_map = load_key_map(source_path, allow_missing=False)
    hashed = hash_access_keys(key_map)
    save_key_map(out_path, hashed)
    return len(hashed)


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)

    if not (
        args.list
        or args.add is not None
        or args.remove is not None
        or args.apply
        or args.export_hashed is not None
    ):
        parser.error(
            "at least one of --list, --add, --remove, --apply, or --export-hashed is required"
        )

    try:
        if args.list:
            users = list_users(args.file)
            for user in users:
                print(user)
            if not users:
                print("(no users)", file=sys.stderr)
        elif args.add is not None:
            user, key = add_user(args.file, args.add)
            print(f"Added user '{user}': {key}")
        elif args.remove is not None:
            user = remove_user(args.file, args.remove)
            print(f"Removed user '{user}'")

        if args.apply:
            count = apply_access_keys(args.file)
            print(
                f"Uploaded {ACCESS_KEYS_SECRET_NAME} ({count} user(s)) to worker '{DEFAULT_WORKER_NAME}'"
            )

        if args.export_hashed is not None:
            count = export_hashed_access_keys(args.file, args.export_hashed)
            print(
                f"Exported hashed {ACCESS_KEYS_SECRET_NAME} ({count} user(s)) to '{args.export_hashed}'"
            )
        return 0
    except (FileNotFoundError, KeyError, RuntimeError, ValueError, json.JSONDecodeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
