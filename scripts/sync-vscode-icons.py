#!/usr/bin/env python3
"""Sync upstream `vscode-icons/vscode-icons` into `crates/file_icons`.

Reads `src/iconsManifest/{languages,supportedExtensions,supportedFolders}.ts`
and verbatim unmodified SVGs from `icons/`, then generates:
  - `crates/file_icons/data/vscode-icons.pack` (binary index header + block-deflated verbatim SVG archive)

No upstream SVG bytes are altered at any point.
"""

from __future__ import annotations

import argparse
import json
import struct
import subprocess
import sys
import tempfile
import zlib
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO_URL = "https://github.com/vscode-icons/vscode-icons.git"
TARGET_BLOCK_RAW_BYTES = 64 * 1024
PACK_MAGIC = b"NMDFIPK1"
HEADER_SIZE = 128

# Common VS Code built-in grammar extensions not enumerated in `languages.ts`'s
# `knownExtensions` list. Applied at lowest precedence (only when upstream
# `vscode-icons` has no explicit mapping for the extension).
EXTRA_VSCODE_LANGUAGE_EXTENSIONS: dict[str, str] = {
    "cc": "cpp",
    "cxx": "cpp",
    "c++": "cpp",
    "cp": "cpp",
    "inl": "cpp",
    "ipp": "cpp",
    "tpp": "cpp",
    "htm": "html",
    "xhtml": "html",
    "cmd": "bat",
    "kts": "kotlin",
    "zsh": "shell",
    "bash": "shell",
    "sh": "shell",
    "plist": "xml",
    "podspec": "ruby",
    "m4": "shell",
    "conf": "config",
    "cfg": "config",
    "ini": "ini",
}


class TsParser:
    """Minimal recursive-descent parser for TypeScript object/array literals."""

    def __init__(self, text: str) -> None:
        self.text = text
        self.n = len(text)
        self.i = 0

    def skip_ws_and_comments(self) -> None:
        while self.i < self.n:
            ch = self.text[self.i]
            if ch in " \t\r\n":
                self.i += 1
            elif self.text.startswith("//", self.i):
                nl = self.text.find("\n", self.i + 2)
                self.i = self.n if nl == -1 else nl + 1
            elif self.text.startswith("/*", self.i):
                end = self.text.find("*/", self.i + 2)
                if end == -1:
                    raise ValueError("unterminated block comment")
                self.i = end + 2
            else:
                break

    def peek(self) -> str:
        self.skip_ws_and_comments()
        return self.text[self.i] if self.i < self.n else ""

    def expect(self, ch: str) -> None:
        self.skip_ws_and_comments()
        if self.i >= self.n or self.text[self.i] != ch:
            ctx = self.text[max(0, self.i - 30) : self.i + 30]
            raise ValueError(f"expected {ch!r} at offset {self.i}: {ctx!r}")
        self.i += 1

    def parse_string(self) -> str:
        self.skip_ws_and_comments()
        quote = self.text[self.i]
        assert quote in ("'", '"')
        self.i += 1
        out: list[str] = []
        while self.i < self.n:
            ch = self.text[self.i]
            if ch == quote:
                self.i += 1
                return "".join(out)
            if ch == "\\":
                self.i += 1
                if self.i >= self.n:
                    raise ValueError("unterminated escape")
                esc = self.text[self.i]
                self.i += 1
                if esc == "n":
                    out.append("\n")
                elif esc == "r":
                    out.append("\r")
                elif esc == "t":
                    out.append("\t")
                elif esc in ("'", '"', "\\"):
                    out.append(esc)
                elif esc == "u":
                    hex_str = self.text[self.i : self.i + 4]
                    self.i += 4
                    out.append(chr(int(hex_str, 16)))
                else:
                    out.append(esc)
            else:
                out.append(ch)
                self.i += 1
        raise ValueError("unterminated string literal")

    def parse_ident(self) -> str:
        self.skip_ws_and_comments()
        start = self.i
        while self.i < self.n and (self.text[self.i].isalnum() or self.text[self.i] in "_$."):
            self.i += 1
        if self.i == start:
            ctx = self.text[max(0, self.i - 30) : self.i + 30]
            raise ValueError(f"expected identifier at offset {self.i}: {ctx!r}")
        return self.text[start : self.i]

    def parse_value(self) -> Any:
        ch = self.peek()
        if ch == "{":
            return self.parse_object()
        if ch == "[":
            return self.parse_array()
        if ch in ("'", '"'):
            return self.parse_string()
        ident = self.parse_ident()
        if ident == "true":
            return True
        if ident == "false":
            return False
        if ident == "null":
            return None
        # Numeric or dotted reference like `languages.rust`
        try:
            return int(ident)
        except ValueError:
            return ("REF", ident)

    def parse_array(self) -> list[Any]:
        self.expect("[")
        items: list[Any] = []
        while True:
            if self.peek() == "]":
                self.i += 1
                return items
            items.append(self.parse_value())
            if self.peek() == ",":
                self.i += 1
            elif self.peek() == "]":
                self.i += 1
                return items
            else:
                raise ValueError(f"expected ',' or ']' at offset {self.i}")

    def parse_object(self) -> dict[str, Any]:
        self.expect("{")
        obj: dict[str, Any] = {}
        while True:
            ch = self.peek()
            if ch == "}":
                self.i += 1
                return obj
            if ch in ("'", '"'):
                key = self.parse_string()
            else:
                key = self.parse_ident()
            self.expect(":")
            val = self.parse_value()
            obj[key] = val
            if self.peek() == ",":
                self.i += 1
            elif self.peek() == "}":
                self.i += 1
                return obj
            else:
                raise ValueError(f"expected ',' or '}}' at offset {self.i}")


def parse_ts_export_const(path: Path, const_name: str) -> Any:
    text = path.read_text(encoding="utf-8")
    marker = f"export const {const_name}"
    idx = text.find(marker)
    if idx == -1:
        raise ValueError(f"cannot find {marker!r} in {path}")
    eq_idx = text.find("=", idx + len(marker))
    if eq_idx == -1:
        raise ValueError(f"cannot find '=' after {marker!r} in {path}")
    parser = TsParser(text[eq_idx + 1 :])
    return parser.parse_value()


def remove_first_dot(ext: str) -> str:
    return ext[1:] if ext.startswith(".") else ext


def combine_globs(a: list[str], b: list[str]) -> list[str]:
    return [f"{x}.{y}" for x in a for y in b]


@dataclass
class SvgRecord:
    filename: str
    raw_bytes: bytes
    block_idx: int = 0
    offset: int = 0


def build_case_tables(
    mapping: dict[str, int],
) -> tuple[list[tuple[str, int]], list[tuple[str, int]]]:
    """Split a mapping into case-insensitive lowercase entries plus exact-case overrides.

    When two keys collide only in ASCII case (e.g. `.C` vs `.c`) and point to different
    icons, both exact keys go into the exact-case table and the lowercase key is kept
    in the fallback table (preferring the all-lowercase entry if present).
    """
    by_lower: dict[str, list[tuple[str, int]]] = {}
    for key, icon_idx in mapping.items():
        by_lower.setdefault(key.lower(), []).append((key, icon_idx))

    exact: list[tuple[str, int]] = []
    lower: list[tuple[str, int]] = []

    for low_key, entries in sorted(by_lower.items()):
        distinct_icons = {icon_idx for _, icon_idx in entries}
        if len(distinct_icons) == 1:
            lower.append((low_key, entries[0][1]))
        else:
            for orig_key, icon_idx in sorted(entries):
                exact.append((orig_key, icon_idx))
            # Lowercase fallback prefers an all-lowercase key when present.
            fallback_icon = next(
                (icon_idx for orig_key, icon_idx in entries if orig_key == low_key),
                entries[0][1],
            )
            lower.append((low_key, fallback_icon))

    exact.sort(key=lambda item: item[0].encode("utf-8"))
    lower.sort(key=lambda item: item[0].encode("utf-8"))
    return exact, lower


def encode_binary_pack(
    *,
    version: str,
    commit: str,
    default_file_icon: int,
    default_folder_closed_icon: int,
    default_folder_opened_icon: int,
    blocks_meta: list[tuple[int, int, int]],
    svg_blobs: list[tuple[str, int, int, int]],  # (name, block_idx, offset, len)
    icons: list[tuple[int, int]],  # (dark_svg, light_svg)
    folders: list[tuple[int, int]],  # (closed_icon, opened_icon)
    exact_file_names: list[tuple[str, int]],
    lower_file_names: list[tuple[str, int]],
    exact_file_exts: list[tuple[str, int]],
    lower_file_exts: list[tuple[str, int]],
    exact_folder_names: list[tuple[str, int]],
    lower_folder_names: list[tuple[str, int]],
    payload_bytes: bytes,
) -> bytes:
    """Serialize all lookup tables, string pool, and deflated blocks into a single binary pack."""
    string_pool = bytearray()
    interned: dict[str, tuple[int, int]] = {}

    def intern(value: str) -> tuple[int, int]:
        cached = interned.get(value)
        if cached is not None:
            return cached
        raw = value.encode("utf-8")
        if len(raw) > 0xFFFF:
            raise ValueError(f"string exceeds u16 length: {value!r}")
        off = len(string_pool)
        string_pool.extend(raw)
        pair = (off, len(raw))
        interned[value] = pair
        return pair

    version_off, version_len = intern(version)
    commit_off, commit_len = intern(commit)

    blocks_buf = bytearray()
    for comp_offset, comp_len, raw_len in blocks_meta:
        blocks_buf.extend(struct.pack("<III", comp_offset, comp_len, raw_len))

    svg_blobs_buf = bytearray()
    for name, block_idx, offset, blob_len in svg_blobs:
        name_off, name_len = intern(name)
        svg_blobs_buf.extend(
            struct.pack("<IHHII", name_off, name_len, block_idx, offset, blob_len)
        )

    icons_buf = bytearray()
    for dark_svg, light_svg in icons:
        icons_buf.extend(struct.pack("<HH", dark_svg, light_svg))

    folders_buf = bytearray()
    for closed_icon, opened_icon in folders:
        folders_buf.extend(struct.pack("<HH", closed_icon, opened_icon))

    def pack_lookup_table(items: list[tuple[str, int]]) -> bytes:
        sorted_items = sorted(items, key=lambda item: item[0].encode("utf-8"))
        buf = bytearray()
        for key, val in sorted_items:
            key_off, key_len = intern(key)
            buf.extend(struct.pack("<IHH", key_off, key_len, val))
        return bytes(buf)

    t_exact_file_names = pack_lookup_table(exact_file_names)
    t_file_names = pack_lookup_table(lower_file_names)
    t_exact_file_exts = pack_lookup_table(exact_file_exts)
    t_file_exts = pack_lookup_table(lower_file_exts)
    t_exact_folder_names = pack_lookup_table(exact_folder_names)
    t_folder_names = pack_lookup_table(lower_folder_names)

    body = bytearray()

    def append_section(data: bytes | bytearray) -> int:
        # 4-byte align each section for clean inspection and deterministic layout.
        pad = (-len(body)) & 3
        if pad:
            body.extend(b"\x00" * pad)
        off = HEADER_SIZE + len(body)
        body.extend(data)
        return off

    strings_off = append_section(string_pool)
    blocks_off = append_section(blocks_buf)
    svg_blobs_off = append_section(svg_blobs_buf)
    icons_off = append_section(icons_buf)
    folders_off = append_section(folders_buf)
    exact_file_names_off = append_section(t_exact_file_names)
    file_names_off = append_section(t_file_names)
    exact_file_exts_off = append_section(t_exact_file_exts)
    file_exts_off = append_section(t_file_exts)
    exact_folder_names_off = append_section(t_exact_folder_names)
    folder_names_off = append_section(t_folder_names)
    payload_off = append_section(payload_bytes)

    header = struct.pack(
        "<8sHHHH28I",
        PACK_MAGIC,
        default_file_icon,
        default_folder_closed_icon,
        default_folder_opened_icon,
        0,
        strings_off,
        len(string_pool),
        version_off,
        version_len,
        commit_off,
        commit_len,
        blocks_off,
        len(blocks_meta),
        svg_blobs_off,
        len(svg_blobs),
        icons_off,
        len(icons),
        folders_off,
        len(folders),
        exact_file_names_off,
        len(exact_file_names),
        file_names_off,
        len(lower_file_names),
        exact_file_exts_off,
        len(exact_file_exts),
        file_exts_off,
        len(lower_file_exts),
        exact_folder_names_off,
        len(exact_folder_names),
        folder_names_off,
        len(lower_folder_names),
        payload_off,
        len(payload_bytes),
    )
    assert len(header) == HEADER_SIZE, f"unexpected header size: {len(header)}"
    return header + bytes(body)


def resolve_upstream_metadata(src_dir: Path) -> tuple[str, str]:
    pkg = json.loads((src_dir / "package.json").read_text(encoding="utf-8"))
    version = str(pkg.get("version", "unknown"))
    commit = "unknown"
    try:
        out = subprocess.check_output(
            ["git", "-C", str(src_dir), "rev-parse", "HEAD"],
            text=True,
            stderr=subprocess.DEVNULL,
        )
        commit = out.strip()
    except Exception:
        pass
    return version, commit


def sync(src_dir: Path, repo_root: Path) -> None:
    manifest_dir = src_dir / "src" / "iconsManifest"
    icons_dir = src_dir / "icons"
    if not manifest_dir.is_dir() or not icons_dir.is_dir():
        raise SystemExit(f"Invalid vscode-icons directory: {src_dir}")

    version, commit = resolve_upstream_metadata(src_dir)
    languages_map: dict[str, dict[str, Any]] = parse_ts_export_const(
        manifest_dir / "languages.ts", "languages"
    )
    files_spec: dict[str, Any] = parse_ts_export_const(
        manifest_dir / "supportedExtensions.ts", "extensions"
    )
    folders_spec: dict[str, Any] = parse_ts_export_const(
        manifest_dir / "supportedFolders.ts", "extensions"
    )

    # Track unique SVG filenames -> index (added on demand).
    svg_records: dict[str, SvgRecord] = {}

    def register_svg(filename: str) -> str:
        if filename not in svg_records:
            svg_path = icons_dir / filename
            if not svg_path.is_file():
                raise FileNotFoundError(f"Missing upstream SVG: {svg_path}")
            svg_records[filename] = SvgRecord(
                filename=filename,
                raw_bytes=svg_path.read_bytes(),
            )
        return filename

    # Icon entries store `(dark_svg_filename, light_svg_filename)`.
    icon_entries: list[tuple[str, str]] = []
    icon_key_to_idx: dict[tuple[str, str], int] = {}

    def register_icon(dark_svg: str, light_svg: str | None = None) -> int:
        register_svg(dark_svg)
        effective_light = light_svg if light_svg else dark_svg
        register_svg(effective_light)
        pair = (dark_svg, effective_light)
        idx = icon_key_to_idx.get(pair)
        if idx is None:
            idx = len(icon_entries)
            icon_entries.append(pair)
            icon_key_to_idx[pair] = idx
        return idx

    # Defaults (fixed low indices for fast const access).
    default_file_icon = register_icon("default_file.svg")
    default_folder_closed_icon = register_icon("default_folder.svg")
    default_folder_opened_icon = register_icon("default_folder_opened.svg")

    # Build file mappings following `ManifestBuilder.buildFiles` + `buildAPIJsonStructure`:
    # 1. Filter `!disabled && icon`
    # 2. Sort by `icon` ascending
    # 3. Populate language `knownExtensions` / `knownFilenames` first
    # 4. Overwrite with explicit `extensions` + `combine(filenamesGlob, extensionsGlob)`
    lang_file_extensions: dict[str, int] = {}
    lang_file_names: dict[str, int] = {}
    explicit_file_extensions: dict[str, int] = {}
    explicit_file_names: dict[str, int] = {}

    supported_files = [
        entry
        for entry in files_spec["supported"]
        if entry.get("icon") and not entry.get("disabled", False)
    ]
    supported_files.sort(key=lambda e: e["icon"])

    icon_name_to_file_idx: dict[str, int] = {}

    for entry in supported_files:
        icon = entry["icon"]
        has_light = bool(entry.get("light", False))
        dark_svg = f"file_type_{icon}.svg"
        light_svg = f"file_type_light_{icon}.svg" if has_light else None
        icon_idx = register_icon(dark_svg, light_svg)
        icon_name_to_file_idx[icon] = icon_idx

        for lang_ref in entry.get("languages") or []:
            if isinstance(lang_ref, tuple) and lang_ref[0] == "REF":
                ref_name = lang_ref[1]
                assert ref_name.startswith("languages."), f"unexpected ref: {ref_name}"
                lang_key = ref_name.split(".", 1)[1]
                lang_obj = languages_map[lang_key]
            else:
                lang_obj = lang_ref
            for ext in lang_obj.get("knownExtensions") or []:
                lang_file_extensions[remove_first_dot(ext)] = icon_idx
            for name in lang_obj.get("knownFilenames") or []:
                lang_file_names[name] = icon_idx

        is_filename = bool(entry.get("filename", False))
        all_exts: list[str] = list(entry.get("extensions") or [])
        fn_glob = entry.get("filenamesGlob") or []
        ext_glob = entry.get("extensionsGlob") or []
        if fn_glob and ext_glob:
            all_exts.extend(combine_globs(fn_glob, ext_glob))

        for ext in all_exts:
            if is_filename:
                explicit_file_names[ext] = icon_idx
            else:
                explicit_file_extensions[remove_first_dot(ext)] = icon_idx

    # Language mappings first, explicit mappings overwrite them.
    merged_file_extensions: dict[str, int] = {
        **lang_file_extensions,
        **explicit_file_extensions,
    }
    merged_file_names: dict[str, int] = {
        **lang_file_names,
        **explicit_file_names,
    }

    # Supplement missing VS Code built-in grammar extensions at lowest precedence.
    existing_lower_exts = {k.lower() for k in merged_file_extensions}
    for ext, icon_name in EXTRA_VSCODE_LANGUAGE_EXTENSIONS.items():
        if ext.lower() not in existing_lower_exts and icon_name in icon_name_to_file_idx:
            merged_file_extensions[ext] = icon_name_to_file_idx[icon_name]
            existing_lower_exts.add(ext.lower())

    # Build folder mappings following `ManifestBuilder.buildFolders`.
    folder_entries: list[tuple[int, int]] = []
    folder_pair_to_idx: dict[tuple[int, int], int] = {}
    folder_names_map: dict[str, int] = {}

    supported_folders = [
        entry
        for entry in folders_spec["supported"]
        if entry.get("icon") and not entry.get("disabled", False)
    ]
    supported_folders.sort(key=lambda e: e["icon"])

    for entry in supported_folders:
        icon = entry["icon"]
        has_light = bool(entry.get("light", False))
        closed_idx = register_icon(
            f"folder_type_{icon}.svg",
            f"folder_type_light_{icon}.svg" if has_light else None,
        )
        opened_idx = register_icon(
            f"folder_type_{icon}_opened.svg",
            f"folder_type_light_{icon}_opened.svg" if has_light else None,
        )
        pair = (closed_idx, opened_idx)
        f_idx = folder_pair_to_idx.get(pair)
        if f_idx is None:
            f_idx = len(folder_entries)
            folder_entries.append(pair)
            folder_pair_to_idx[pair] = f_idx

        for name in entry.get("extensions") or []:
            folder_names_map[name] = f_idx

    # Pack all referenced SVGs verbatim into ~64 KiB raw-DEFLATE blocks.
    # Sort filenames lexicographically so structurally similar icons share a deflate window.
    sorted_svgs = sorted(svg_records.values(), key=lambda r: r.filename)
    svg_name_to_id: dict[str, int] = {
        rec.filename: idx for idx, rec in enumerate(sorted_svgs)
    }

    blocks_meta: list[tuple[int, int, int]] = []  # (comp_offset, comp_len, raw_len)
    pack_chunks: list[bytes] = []
    current_raw = bytearray()
    current_block_idx = 0

    def flush_block() -> None:
        nonlocal current_block_idx
        if not current_raw:
            return
        compressor = zlib.compressobj(level=9, method=zlib.DEFLATED, wbits=-15)
        compressed = compressor.compress(bytes(current_raw)) + compressor.flush()
        comp_offset = sum(len(c) for c in pack_chunks)
        blocks_meta.append((comp_offset, len(compressed), len(current_raw)))
        pack_chunks.append(compressed)
        current_raw.clear()
        current_block_idx += 1

    for rec in sorted_svgs:
        if current_raw and len(current_raw) + len(rec.raw_bytes) > TARGET_BLOCK_RAW_BYTES:
            flush_block()
        rec.block_idx = current_block_idx
        rec.offset = len(current_raw)
        current_raw.extend(rec.raw_bytes)

    flush_block()
    pack_bytes = b"".join(pack_chunks)

    # Split mappings into exact-case overrides (only for case collisions) + lowercase tables.
    exact_file_names, lower_file_names = build_case_tables(merged_file_names)
    exact_file_exts, lower_file_exts = build_case_tables(merged_file_extensions)
    exact_folder_names, lower_folder_names = build_case_tables(folder_names_map)

    out_crate = repo_root / "crates" / "file_icons"
    data_dir = out_crate / "data"
    data_dir.mkdir(parents=True, exist_ok=True)

    svg_blobs_spec = [
        (rec.filename, rec.block_idx, rec.offset, len(rec.raw_bytes))
        for rec in sorted_svgs
    ]
    icons_spec = [
        (svg_name_to_id[dark_svg], svg_name_to_id[light_svg])
        for dark_svg, light_svg in icon_entries
    ]
    full_pack = encode_binary_pack(
        version=version,
        commit=commit,
        default_file_icon=default_file_icon,
        default_folder_closed_icon=default_folder_closed_icon,
        default_folder_opened_icon=default_folder_opened_icon,
        blocks_meta=blocks_meta,
        svg_blobs=svg_blobs_spec,
        icons=icons_spec,
        folders=folder_entries,
        exact_file_names=exact_file_names,
        lower_file_names=lower_file_names,
        exact_file_exts=exact_file_exts,
        lower_file_exts=lower_file_exts,
        exact_folder_names=exact_folder_names,
        lower_folder_names=lower_folder_names,
        payload_bytes=pack_bytes,
    )

    pack_path = data_dir / "vscode-icons.pack"
    pack_path.write_bytes(full_pack)

    total_raw = sum(len(r.raw_bytes) for r in sorted_svgs)
    print(f"Synced vscode-icons v{version} ({commit[:10]})")
    print(f"  SVGs packed (verbatim): {len(sorted_svgs)}")
    print(f"  Icon entries:           {len(icon_entries)}")
    print(f"  Folder entries:         {len(folder_entries)}")
    print(
        f"  File names:             {len(lower_file_names)} (+ {len(exact_file_names)} exact-case overrides)"
    )
    print(
        f"  File extensions:        {len(lower_file_exts)} (+ {len(exact_file_exts)} exact-case overrides)"
    )
    print(
        f"  Folder names:           {len(lower_folder_names)} (+ {len(exact_folder_names)} exact-case overrides)"
    )
    print(
        f"  Archive size:           {len(full_pack):,} bytes total ({len(pack_bytes):,} payload across {len(blocks_meta)} blocks, from {total_raw:,} raw bytes, {len(pack_bytes) * 100.0 / total_raw:.1f}%)"
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--source",
        type=Path,
        default=None,
        help="Path to an existing local clone of vscode-icons/vscode-icons",
    )
    parser.add_argument(
        "--ref",
        default="",
        help="Optional git tag/branch/commit to clone when --source is omitted",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent

    if args.source is not None:
        sync(args.source.resolve(), repo_root)
        return 0

    with tempfile.TemporaryDirectory(prefix="vscode-icons-sync-") as tmp_dir:
        clone_dir = Path(tmp_dir) / "vscode-icons"
        cmd = ["git", "clone", "--depth", "1"]
        if args.ref:
            cmd.extend(["--branch", args.ref])
        cmd.extend([REPO_URL, str(clone_dir)])
        subprocess.run(cmd, check=True)
        sync(clone_dir, repo_root)

    return 0


if __name__ == "__main__":
    sys.exit(main())
