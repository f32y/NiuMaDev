#!/usr/bin/env python3
"""Cloudflare R2 CI cache helper for NiuMaDev (libghostty-vt artifacts + bucket size cap).

Subcommands:
  ghostty-key     Print the deterministic R2 object key for libghostty-vt.
  ghostty-restore Download cached libghostty-vt install prefix (lib/ + include/)
                  and export LIBGHOSTTY_VT_INSTALL_DIR on cache hit.
  ghostty-save    Pack and upload freshly source-built libghostty-vt install
                  prefix to R2 on cache miss.
  prune           Enforce a soft/hard bucket storage cap via S3 ListObjectsV2
                  and DeleteObjects so free-tier R2 storage never exceeds 10 GB.

Uses only the Python standard library (S3 SigV4 over urllib) so Windows and
macOS runners need no extra CLI tools or packages.
"""

from __future__ import annotations

import argparse
import base64
import datetime
import hashlib
import hmac
import io
import os
import shutil
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path
from xml.sax.saxutils import escape as xml_escape

CACHE_FORMAT_VERSION = "v1"
GHOSTTY_KEY_PREFIX = "libghostty-vt"
SCCACHE_KEY_PREFIX = "sccache/"
RETRYABLE_HTTP_CODES = {429, 500, 502, 503, 504}
MAX_ATTEMPTS = 3
DELETE_BATCH_SIZE = 1000
BYTES_PER_GB = 1_000_000_000


@dataclass(frozen=True)
class BucketObject:
    key: str
    size: int
    last_modified: str


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def warn(message: str) -> None:
    sys.stderr.write(f"::warning::r2-ci-cache: {message}\n")
    sys.stderr.flush()


def archive_filename_for_target(target: str) -> str:
    if "windows" in target:
        return "ghostty-vt-static.lib"
    return "libghostty-vt.a"


def normalize_lf(data: bytes) -> bytes:
    return data.replace(b"\r\n", b"\n")


def compute_ghostty_key(
    repo_root: Path,
    target: str,
    zig_version: str,
    optimize: str,
    deployment_target: str = "",
) -> str:
    sys_crate = repo_root / "third_party" / "libghostty-vt-sys"
    build_rs = sys_crate / "build.rs"
    patches_dir = sys_crate / "patches"

    if not build_rs.is_file():
        raise FileNotFoundError(f"missing {build_rs}")
    if not patches_dir.is_dir():
        raise FileNotFoundError(f"missing {patches_dir}")

    hasher = hashlib.sha256()
    for field in (
        f"format={CACHE_FORMAT_VERSION}\n",
        f"target={target}\n",
        f"zig={zig_version}\n",
        f"optimize={optimize}\n",
        f"deployment_target={deployment_target}\n",
    ):
        hasher.update(field.encode("utf-8"))

    hasher.update(b"file=build.rs\n")
    hasher.update(normalize_lf(build_rs.read_bytes()))
    hasher.update(b"\n")

    for patch in sorted(patches_dir.glob("*.patch"), key=lambda p: p.name):
        hasher.update(f"patch={patch.name}\n".encode("utf-8"))
        hasher.update(normalize_lf(patch.read_bytes()))
        hasher.update(b"\n")

    digest = hasher.hexdigest()[:16]
    return f"{GHOSTTY_KEY_PREFIX}/{target}/zig-{zig_version}/{optimize}/{digest}.tar.gz"


def read_r2_config() -> tuple[str, str, str, str] | None:
    bucket = os.environ.get("R2_CACHE_BUCKET", "").strip()
    endpoint = os.environ.get("R2_CACHE_ENDPOINT", "").strip().rstrip("/")
    access_key = (
        os.environ.get("R2_CACHE_ACCESS_KEY_ID", "").strip()
        or os.environ.get("AWS_ACCESS_KEY_ID", "").strip()
    )
    secret_key = (
        os.environ.get("R2_CACHE_SECRET_ACCESS_KEY", "").strip()
        or os.environ.get("AWS_SECRET_ACCESS_KEY", "").strip()
    )
    if not (bucket and endpoint and access_key and secret_key):
        return None
    return bucket, endpoint, access_key, secret_key


def _hmac_sha256(key: bytes, message: str) -> bytes:
    return hmac.new(key, message.encode("utf-8"), hashlib.sha256).digest()


def _sigv4_sign(
    method: str,
    endpoint: str,
    bucket: str,
    object_key: str,
    access_key: str,
    secret_key: str,
    payload_hash: str,
    query_params: dict[str, str] | None = None,
    extra_headers: dict[str, str] | None = None,
    now: datetime.datetime | None = None,
) -> tuple[str, dict[str, str]]:
    parsed = urllib.parse.urlsplit(endpoint)
    host = parsed.netloc
    base_path = parsed.path.rstrip("/")
    encoded_bucket = urllib.parse.quote(bucket, safe="")

    stripped_key = object_key.lstrip("/")
    if stripped_key:
        encoded_key = urllib.parse.quote(stripped_key, safe="/-_.~")
        canonical_uri = f"{base_path}/{encoded_bucket}/{encoded_key}"
    else:
        canonical_uri = f"{base_path}/{encoded_bucket}"

    sorted_query = sorted(
        (
            urllib.parse.quote(k, safe="-_.~"),
            urllib.parse.quote(v, safe="-_.~"),
        )
        for k, v in (query_params or {}).items()
    )
    canonical_query = "&".join(f"{k}={v}" for k, v in sorted_query)

    ts = now or datetime.datetime.now(datetime.timezone.utc)
    amz_date = ts.strftime("%Y%m%dT%H%M%SZ")
    date_stamp = ts.strftime("%Y%m%d")
    region = "auto"
    service = "s3"

    headers_lower: dict[str, str] = {
        "host": host,
        "x-amz-content-sha256": payload_hash,
        "x-amz-date": amz_date,
    }
    request_headers: dict[str, str] = {
        "Host": host,
        "x-amz-date": amz_date,
        "x-amz-content-sha256": payload_hash,
    }
    for name, value in (extra_headers or {}).items():
        headers_lower[name.lower()] = value.strip()
        request_headers[name] = value.strip()

    sorted_header_names = sorted(headers_lower)
    canonical_headers = "".join(f"{k}:{headers_lower[k]}\n" for k in sorted_header_names)
    signed_headers = ";".join(sorted_header_names)

    canonical_request = "\n".join(
        [
            method,
            canonical_uri,
            canonical_query,
            canonical_headers,
            signed_headers,
            payload_hash,
        ]
    )
    credential_scope = f"{date_stamp}/{region}/{service}/aws4_request"
    string_to_sign = "\n".join(
        [
            "AWS4-HMAC-SHA256",
            amz_date,
            credential_scope,
            hashlib.sha256(canonical_request.encode("utf-8")).hexdigest(),
        ]
    )

    k_date = _hmac_sha256(("AWS4" + secret_key).encode("utf-8"), date_stamp)
    k_region = _hmac_sha256(k_date, region)
    k_service = _hmac_sha256(k_region, service)
    k_signing = _hmac_sha256(k_service, "aws4_request")
    signature = hmac.new(
        k_signing, string_to_sign.encode("utf-8"), hashlib.sha256
    ).hexdigest()

    request_headers["Authorization"] = (
        f"AWS4-HMAC-SHA256 Credential={access_key}/{credential_scope}, "
        f"SignedHeaders={signed_headers}, Signature={signature}"
    )

    url = f"{parsed.scheme}://{host}{canonical_uri}"
    if canonical_query:
        url = f"{url}?{canonical_query}"
    return url, request_headers


def r2_request(
    method: str,
    config: tuple[str, str, str, str],
    object_key: str,
    body: bytes = b"",
    query_params: dict[str, str] | None = None,
    extra_headers: dict[str, str] | None = None,
    timeout_secs: int = 60,
) -> tuple[int, bytes]:
    bucket, endpoint, access_key, secret_key = config
    payload_hash = hashlib.sha256(body).hexdigest()

    last_error = ""
    for attempt in range(1, MAX_ATTEMPTS + 1):
        url, headers = _sigv4_sign(
            method,
            endpoint,
            bucket,
            object_key,
            access_key,
            secret_key,
            payload_hash,
            query_params=query_params,
            extra_headers=extra_headers,
        )
        if method in ("PUT", "POST"):
            headers["Content-Length"] = str(len(body))

        req = urllib.request.Request(
            url,
            data=body if method in ("PUT", "POST") else None,
            method=method,
            headers=headers,
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout_secs) as resp:
                return resp.status, resp.read()
        except urllib.error.HTTPError as err:
            err_body = err.read()
            if err.code not in RETRYABLE_HTTP_CODES or attempt == MAX_ATTEMPTS:
                return err.code, err_body
            last_error = f"HTTP {err.code}"
        except (urllib.error.URLError, TimeoutError, OSError) as err:
            last_error = str(err)
            if attempt == MAX_ATTEMPTS:
                raise RuntimeError(last_error) from err

        time.sleep(float(attempt))

    raise RuntimeError(last_error or "R2 request failed")


def _strip_xml_ns(tag: str) -> str:
    if "}" in tag:
        return tag.split("}", 1)[1]
    return tag


def parse_list_objects_v2(xml_bytes: bytes) -> tuple[list[BucketObject], str | None]:
    root = ET.fromstring(xml_bytes)
    objects: list[BucketObject] = []
    is_truncated = False
    next_token: str | None = None

    for child in root:
        name = _strip_xml_ns(child.tag)
        if name == "IsTruncated" and child.text:
            is_truncated = child.text.strip().lower() == "true"
        elif name == "NextContinuationToken" and child.text:
            next_token = child.text.strip()
        elif name == "Contents":
            key = ""
            size = 0
            last_modified = ""
            for field in child:
                fname = _strip_xml_ns(field.tag)
                text = (field.text or "").strip()
                if fname == "Key":
                    key = text
                elif fname == "Size" and text:
                    size = int(text)
                elif fname == "LastModified":
                    last_modified = text
            if key:
                objects.append(BucketObject(key=key, size=size, last_modified=last_modified))

    return objects, (next_token if is_truncated else None)


def list_all_objects(config: tuple[str, str, str, str]) -> list[BucketObject]:
    all_objects: list[BucketObject] = []
    continuation: str | None = None

    while True:
        params: dict[str, str] = {"list-type": "2", "max-keys": "1000"}
        if continuation:
            params["continuation-token"] = continuation

        status, body = r2_request("GET", config, "", query_params=params)
        if status != 200:
            detail = body.decode("utf-8", "replace")[:240]
            raise RuntimeError(f"ListObjectsV2 returned HTTP {status}: {detail}")

        page, continuation = parse_list_objects_v2(body)
        all_objects.extend(page)
        if not continuation:
            break

    return all_objects


def build_delete_objects_xml(keys: list[str]) -> bytes:
    items = "".join(f"<Object><Key>{xml_escape(key)}</Key></Object>" for key in keys)
    xml = f'<?xml version="1.0" encoding="UTF-8"?><Delete><Quiet>true</Quiet>{items}</Delete>'
    return xml.encode("utf-8")


def delete_objects_batch(config: tuple[str, str, str, str], keys: list[str]) -> int:
    deleted = 0
    for idx in range(0, len(keys), DELETE_BATCH_SIZE):
        batch = keys[idx : idx + DELETE_BATCH_SIZE]
        xml_body = build_delete_objects_xml(batch)
        content_md5 = base64.b64encode(hashlib.md5(xml_body).digest()).decode("ascii")
        status, resp = r2_request(
            "POST",
            config,
            "",
            body=xml_body,
            query_params={"delete": ""},
            extra_headers={
                "Content-MD5": content_md5,
                "Content-Type": "application/xml",
            },
            timeout_secs=120,
        )
        if status != 200:
            detail = resp.decode("utf-8", "replace")[:240]
            raise RuntimeError(f"DeleteObjects returned HTTP {status}: {detail}")

        root = ET.fromstring(resp) if resp.strip() else None
        errors = 0
        if root is not None:
            for child in root:
                if _strip_xml_ns(child.tag) == "Error":
                    errors += 1
        deleted += len(batch) - errors
        if errors:
            warn(f"DeleteObjects reported {errors} object error(s) in batch of {len(batch)}")

    return deleted


def plan_evictions(
    objects: list[BucketObject],
    max_bytes: int,
    target_bytes: int,
    protect_keys: set[str],
) -> tuple[int, list[BucketObject]]:
    total_bytes = sum(obj.size for obj in objects)
    if total_bytes <= max_bytes:
        return total_bytes, []

    def eviction_rank(obj: BucketObject) -> tuple[int, str, str]:
        # Evict oldest sccache entries first; only touch libghostty-vt entries as a
        # last resort so tiny source-built VT archives survive cache pressure.
        if obj.key.startswith(SCCACHE_KEY_PREFIX):
            tier = 0
        elif obj.key.startswith(f"{GHOSTTY_KEY_PREFIX}/"):
            tier = 2
        else:
            tier = 1
        return (tier, obj.last_modified, obj.key)

    candidates = [obj for obj in objects if obj.key not in protect_keys]
    candidates.sort(key=eviction_rank)

    remaining = total_bytes
    evict: list[BucketObject] = []
    for obj in candidates:
        if remaining <= target_bytes:
            break
        evict.append(obj)
        remaining -= obj.size

    return total_bytes, evict


def locate_ghostty_install(build_dir: Path, archive_name: str) -> tuple[Path, Path]:
    if not build_dir.is_dir():
        raise FileNotFoundError(f"build directory not found: {build_dir}")

    candidates: list[tuple[float, Path, Path]] = []
    for install_dir in build_dir.glob("libghostty-vt-sys*/out/ghostty-install"):
        archive = install_dir / "lib" / archive_name
        headers = install_dir / "include"
        if archive.is_file() and (headers / "ghostty" / "vt.h").is_file():
            candidates.append((archive.stat().st_mtime, archive, headers))

    if not candidates:
        for install_dir in build_dir.rglob("ghostty-install"):
            if "libghostty-vt-sys" not in str(install_dir):
                continue
            archive = install_dir / "lib" / archive_name
            headers = install_dir / "include"
            if archive.is_file() and (headers / "ghostty" / "vt.h").is_file():
                candidates.append((archive.stat().st_mtime, archive, headers))

    if not candidates:
        raise FileNotFoundError(
            f"no ghostty-install containing lib/{archive_name} under {build_dir}"
        )

    candidates.sort(key=lambda item: item[0], reverse=True)
    _, archive, headers = candidates[0]
    return archive, headers


def pack_install_tarball(archive_path: Path, include_dir: Path) -> bytes:
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz", compresslevel=6) as tf:
        def add_normalized(src: Path, arcname: str) -> None:
            info = tf.gettarinfo(str(src), arcname=arcname)
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            info.mtime = 0
            if src.is_file():
                with src.open("rb") as fh:
                    tf.addfile(info, fh)
            else:
                tf.addfile(info)

        add_normalized(archive_path, f"lib/{archive_path.name}")
        for entry in sorted(include_dir.rglob("*")):
            if entry.is_file():
                rel = entry.relative_to(include_dir).as_posix()
                add_normalized(entry, f"include/{rel}")

    return buf.getvalue()


def extract_install_tarball(data: bytes, destination: Path, archive_name: str) -> None:
    staging = destination.parent / f".{destination.name}.staging-{os.getpid()}"
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(parents=True, exist_ok=True)

    try:
        staging_resolved = staging.resolve()
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as tf:
            for member in tf.getmembers():
                if not member.isfile() and not member.isdir():
                    raise ValueError(f"unsupported tar member type: {member.name}")
                target_path = (staging / member.name).resolve()
                if staging_resolved not in target_path.parents and target_path != staging_resolved:
                    raise ValueError(f"unsafe tar member path: {member.name}")
                if member.isdir():
                    target_path.mkdir(parents=True, exist_ok=True)
                else:
                    target_path.parent.mkdir(parents=True, exist_ok=True)
                    extracted = tf.extractfile(member)
                    if extracted is None:
                        raise ValueError(f"failed to read tar member: {member.name}")
                    with extracted, target_path.open("wb") as out:
                        shutil.copyfileobj(extracted, out)

        expected_lib = staging / "lib" / archive_name
        expected_hdr = staging / "include" / "ghostty" / "vt.h"
        if not expected_lib.is_file() or not expected_hdr.is_file():
            raise ValueError(
                f"archive missing expected files lib/{archive_name} or include/ghostty/vt.h"
            )

        if destination.exists():
            shutil.rmtree(destination)
        staging.rename(destination)
    except Exception:
        if staging.exists():
            shutil.rmtree(staging, ignore_errors=True)
        raise


def write_kv_file(path_str: str, pairs: dict[str, str]) -> None:
    if not path_str:
        return
    with Path(path_str).open("a", encoding="utf-8", newline="\n") as fh:
        for key, value in pairs.items():
            fh.write(f"{key}={value}\n")


def format_gb(num_bytes: int) -> str:
    return f"{num_bytes / BYTES_PER_GB:.2f} GB"


def cmd_ghostty_key(args: argparse.Namespace, repo_root: Path) -> int:
    key = compute_ghostty_key(
        repo_root, args.target, args.zig_version, args.optimize, args.deployment_target
    )
    print(key)
    return 0


def cmd_ghostty_restore(args: argparse.Namespace, repo_root: Path) -> int:
    key = compute_ghostty_key(
        repo_root, args.target, args.zig_version, args.optimize, args.deployment_target
    )
    config = read_r2_config()
    if config is None:
        print("R2 cache env vars not configured; skipping libghostty-vt restore.")
        write_kv_file(args.github_output, {"hit": "false", "key": key})
        return 0

    archive_name = archive_filename_for_target(args.target)
    try:
        status, body = r2_request("GET", config, key)
    except Exception as exc:
        warn(f"restore failed for {key} ({exc}); falling back to source build")
        write_kv_file(args.github_output, {"hit": "false", "key": key})
        return 0

    if status == 404:
        print(f"R2 libghostty-vt cache miss: {key}")
        write_kv_file(args.github_output, {"hit": "false", "key": key})
        return 0

    if status != 200:
        warn(f"restore returned HTTP {status} for {key}; falling back to source build")
        write_kv_file(args.github_output, {"hit": "false", "key": key})
        return 0

    install_dir = Path(args.install_dir).resolve()
    install_dir.parent.mkdir(parents=True, exist_ok=True)
    try:
        extract_install_tarball(body, install_dir, archive_name)
    except Exception as exc:
        warn(f"corrupt cached archive {key} ({exc}); falling back to source build")
        write_kv_file(args.github_output, {"hit": "false", "key": key})
        return 0

    print(f"R2 libghostty-vt cache hit: {key} ({len(body)} bytes) -> {install_dir}")
    write_kv_file(args.github_env, {"LIBGHOSTTY_VT_INSTALL_DIR": str(install_dir)})
    write_kv_file(
        args.github_output,
        {"hit": "true", "key": key, "install_dir": str(install_dir)},
    )
    return 0


def cmd_ghostty_save(args: argparse.Namespace, repo_root: Path) -> int:
    key = compute_ghostty_key(
        repo_root, args.target, args.zig_version, args.optimize, args.deployment_target
    )
    config = read_r2_config()
    if config is None:
        print("R2 cache env vars not configured; skipping libghostty-vt save.")
        return 0

    try:
        head_status, _ = r2_request("HEAD", config, key)
        if head_status == 200:
            print(f"R2 libghostty-vt cache already populated: {key}")
            return 0
    except Exception as exc:
        warn(f"HEAD check failed for {key} ({exc}); attempting upload anyway")

    archive_name = archive_filename_for_target(args.target)
    build_dir = Path(args.build_dir)
    if not build_dir.is_absolute():
        build_dir = repo_root / build_dir

    try:
        archive_path, include_dir = locate_ghostty_install(build_dir, archive_name)
        payload = pack_install_tarball(archive_path, include_dir)
        status, resp = r2_request(
            "PUT",
            config,
            key,
            body=payload,
            extra_headers={"Content-Type": "application/gzip"},
            timeout_secs=120,
        )
    except Exception as exc:
        warn(f"save failed for {key} ({exc}); continuing without caching")
        return 0

    if status not in (200, 201):
        detail = resp.decode("utf-8", "replace")[:240]
        warn(f"save returned HTTP {status} for {key}: {detail}")
        return 0

    print(f"Saved R2 libghostty-vt cache: {key} ({len(payload)} bytes)")
    return 0


def cmd_prune(args: argparse.Namespace) -> int:
    config = read_r2_config()
    if config is None:
        print("R2 cache env vars not configured; skipping bucket prune.")
        return 0

    max_bytes = int(args.max_gb * BYTES_PER_GB)
    target_bytes = int(args.target_gb * BYTES_PER_GB)
    if max_bytes <= 0 or target_bytes < 0 or target_bytes > max_bytes:
        raise ValueError("--target-gb must satisfy 0 <= target-gb <= max-gb and max-gb > 0")

    protect_keys = {key for key in (args.protect_key or []) if key}

    try:
        objects = list_all_objects(config)
    except Exception as exc:
        warn(f"prune failed to list bucket objects ({exc}); skipping")
        return 0

    total_bytes, evict = plan_evictions(objects, max_bytes, target_bytes, protect_keys)
    if not evict:
        print(
            f"R2 cache within cap: {format_gb(total_bytes)} / {args.max_gb:.2f} GB "
            f"({len(objects)} objects)"
        )
        return 0

    evict_bytes = sum(obj.size for obj in evict)
    if args.dry_run:
        print(
            f"[dry-run] Would prune {len(evict)} objects ({format_gb(evict_bytes)}) "
            f"from {format_gb(total_bytes)} down to {format_gb(total_bytes - evict_bytes)}"
        )
        return 0

    try:
        deleted = delete_objects_batch(config, [obj.key for obj in evict])
    except Exception as exc:
        warn(f"prune delete failed ({exc}); continuing")
        return 0

    print(
        f"Pruned {deleted} objects ({format_gb(evict_bytes)}) from R2 cache: "
        f"{format_gb(total_bytes)} -> {format_gb(total_bytes - evict_bytes)} "
        f"(cap {args.max_gb:.2f} GB)"
    )
    return 0


def run_self_test(repo_root: Path) -> int:
    key_win = compute_ghostty_key(repo_root, "x86_64-pc-windows-msvc", "0.17.1", "ReleaseFast")
    key_mac = compute_ghostty_key(
        repo_root, "aarch64-apple-darwin", "0.17.1", "ReleaseFast", "13.0"
    )
    assert key_win.startswith("libghostty-vt/x86_64-pc-windows-msvc/zig-0.17.1/ReleaseFast/")
    assert key_mac.startswith("libghostty-vt/aarch64-apple-darwin/zig-0.17.1/ReleaseFast/")
    assert key_win != key_mac
    assert normalize_lf(b"a\r\nb\r\n") == b"a\nb\n"

    # Verify SigV4 object GET, ListObjectsV2 query sorting, and DeleteObjects subresource.
    fixed_ts = datetime.datetime(2026, 12, 16, 10, 0, 0, tzinfo=datetime.timezone.utc)
    empty_hash = hashlib.sha256(b"").hexdigest()

    url_get, headers_get = _sigv4_sign(
        "GET",
        "https://acct.r2.cloudflarestorage.com",
        "nmd-ci-cache",
        key_mac,
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
        empty_hash,
        now=fixed_ts,
    )
    assert url_get == f"https://acct.r2.cloudflarestorage.com/nmd-ci-cache/{key_mac}"
    assert headers_get["x-amz-date"] == "20261216T100000Z"

    url_list, _ = _sigv4_sign(
        "GET",
        "https://acct.r2.cloudflarestorage.com",
        "nmd-ci-cache",
        "",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
        empty_hash,
        query_params={"max-keys": "1000", "list-type": "2", "continuation-token": "a/b+c="},
        now=fixed_ts,
    )
    assert url_list == (
        "https://acct.r2.cloudflarestorage.com/nmd-ci-cache"
        "?continuation-token=a%2Fb%2Bc%3D&list-type=2&max-keys=1000"
    )

    del_xml = build_delete_objects_xml(["sccache/a&b", "sccache/c"])
    assert b"<Key>sccache/a&amp;b</Key>" in del_xml
    url_del, headers_del = _sigv4_sign(
        "POST",
        "https://acct.r2.cloudflarestorage.com",
        "nmd-ci-cache",
        "",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
        hashlib.sha256(del_xml).hexdigest(),
        query_params={"delete": ""},
        extra_headers={
            "Content-MD5": base64.b64encode(hashlib.md5(del_xml).digest()).decode("ascii")
        },
        now=fixed_ts,
    )
    assert url_del == "https://acct.r2.cloudflarestorage.com/nmd-ci-cache?delete="
    assert "SignedHeaders=content-md5;host;x-amz-content-sha256;x-amz-date" in headers_del["Authorization"]

    # Verify ListObjectsV2 XML parsing and eviction priority.
    sample_xml = (
        b'<?xml version="1.0" encoding="UTF-8"?>'
        b'<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">'
        b"<IsTruncated>true</IsTruncated>"
        b"<NextContinuationToken>tok-2</NextContinuationToken>"
        b"<Contents><Key>libghostty-vt/old.tar.gz</Key><LastModified>2026-12-01T00:00:00.000Z</LastModified><Size>400</Size></Contents>"
        b"<Contents><Key>sccache/old-crate</Key><LastModified>2026-12-02T00:00:00.000Z</LastModified><Size>500</Size></Contents>"
        b"<Contents><Key>sccache/new-crate</Key><LastModified>2026-12-10T00:00:00.000Z</LastModified><Size>500</Size></Contents>"
        b"</ListBucketResult>"
    )
    objs, token = parse_list_objects_v2(sample_xml)
    assert token == "tok-2" and len(objs) == 3

    total, evict = plan_evictions(objs, max_bytes=1000, target_bytes=800, protect_keys={"libghostty-vt/old.tar.gz"})
    assert total == 1400
    assert [o.key for o in evict] == ["sccache/old-crate", "sccache/new-crate"]

    # Verify locate -> pack -> extract roundtrip and path traversal rejection.
    with tempfile.TemporaryDirectory(prefix="r2-ci-selftest-") as tmp:
        root = Path(tmp)
        install = root / "build" / "libghostty-vt-sys" / "abc123" / "out" / "ghostty-install"
        (install / "lib").mkdir(parents=True)
        (install / "include" / "ghostty").mkdir(parents=True)
        (install / "lib" / "libghostty-vt.a").write_bytes(b"!<arch>\nfake-lib")
        (install / "include" / "ghostty" / "vt.h").write_text("// vt.h\n", encoding="utf-8")

        found_lib, found_inc = locate_ghostty_install(root / "build", "libghostty-vt.a")
        tarball = pack_install_tarball(found_lib, found_inc)
        dest = root / "restored"
        extract_install_tarball(tarball, dest, "libghostty-vt.a")
        assert (dest / "lib" / "libghostty-vt.a").read_bytes() == b"!<arch>\nfake-lib"
        assert (dest / "include" / "ghostty" / "vt.h").read_text(encoding="utf-8") == "// vt.h\n"

        bad_buf = io.BytesIO()
        with tarfile.open(fileobj=bad_buf, mode="w:gz") as tf:
            info = tarfile.TarInfo("../escape.txt")
            info.size = 3
            tf.addfile(info, io.BytesIO(b"bad"))
        try:
            extract_install_tarball(bad_buf.getvalue(), root / "bad-dest", "libghostty-vt.a")
            raise AssertionError("expected path traversal error")
        except ValueError:
            pass

    print(f"self-test passed (win={key_win}, mac={key_mac})")
    return 0


def main(argv: list[str] | None = None) -> int:
    configure_stdio()
    repo_root = Path(__file__).resolve().parent.parent

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="run built-in unit tests")
    sub = parser.add_subparsers(dest="command")

    def add_ghostty_common(p: argparse.ArgumentParser) -> None:
        p.add_argument("--target", required=True, help="Rust target triple")
        p.add_argument("--zig-version", required=True, help="Zig version string (e.g. 0.17.1)")
        p.add_argument("--optimize", default="ReleaseFast", help="Zig OptimizeMode")
        p.add_argument(
            "--deployment-target",
            default="",
            help="Optional OS deployment target (e.g. MACOSX_DEPLOYMENT_TARGET)",
        )

    p_key = sub.add_parser("ghostty-key", help="print computed libghostty-vt R2 object key")
    add_ghostty_common(p_key)

    p_restore = sub.add_parser(
        "ghostty-restore", help="restore cached libghostty-vt install prefix from R2"
    )
    add_ghostty_common(p_restore)
    p_restore.add_argument("--install-dir", required=True, help="destination install prefix")
    p_restore.add_argument(
        "--github-env",
        default=os.environ.get("GITHUB_ENV", ""),
        help="path to GITHUB_ENV file",
    )
    p_restore.add_argument(
        "--github-output",
        default=os.environ.get("GITHUB_OUTPUT", ""),
        help="path to GITHUB_OUTPUT file",
    )

    p_save = sub.add_parser(
        "ghostty-save", help="upload freshly built libghostty-vt install prefix to R2"
    )
    add_ghostty_common(p_save)
    p_save.add_argument(
        "--build-dir",
        default="target/release/build",
        help="Cargo profile build directory containing libghostty-vt-sys output",
    )

    p_prune = sub.add_parser("prune", help="evict oldest R2 cache objects above storage cap")
    p_prune.add_argument("--max-gb", type=float, default=7.5, help="trigger cap in GB (default: 7.5)")
    p_prune.add_argument(
        "--target-gb",
        type=float,
        default=6.0,
        help="target usage after pruning in GB (default: 6.0)",
    )
    p_prune.add_argument(
        "--protect-key",
        action="append",
        default=[],
        help="object key that must never be evicted (repeatable)",
    )
    p_prune.add_argument(
        "--dry-run", action="store_true", help="log planned evictions without deleting"
    )

    args = parser.parse_args(argv)
    if args.self_test:
        return run_self_test(repo_root)
    if args.command == "ghostty-key":
        return cmd_ghostty_key(args, repo_root)
    if args.command == "ghostty-restore":
        return cmd_ghostty_restore(args, repo_root)
    if args.command == "ghostty-save":
        return cmd_ghostty_save(args, repo_root)
    if args.command == "prune":
        return cmd_prune(args)

    parser.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
