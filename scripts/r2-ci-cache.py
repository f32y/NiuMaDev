#!/usr/bin/env python3
"""Cloudflare R2 CI cache manager with HMAC-SHA256 integrity verification and size cap.

Subcommands:
  ghostty-key     Print the deterministic R2 object key for libghostty-vt.
  verify-restore  Fail-closed pre-build integrity check against the per-platform
                  HMAC-signed manifest (_meta/manifest-<target>.json), followed
                  by SHA-256 verified restore of libghostty-vt if present.
                  Exits non-zero (stopping CI) on any tampering or mismatch.
  ghostty-save    Pack and upload freshly source-built libghostty-vt install
                  prefix to R2 and output its SHA-256 for manifest sealing.
  seal            Enforce per-platform R2 storage cap (default 3.75 GB -> 3.0 GB
                  per platform so macOS + Windows stay <= 7.5 GB) and write a
                  fresh HMAC-SHA256 signed manifest covering all remaining
                  sccache/<target>/ and libghostty-vt/<target>/ objects.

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
import json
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
from typing import Any
from xml.sax.saxutils import escape as xml_escape

CACHE_FORMAT_VERSION = "v1"
MANIFEST_VERSION = 1
META_PREFIX = "_meta/"
GHOSTTY_KEY_PREFIX = "libghostty-vt"
SCCACHE_KEY_PREFIX = "sccache"
RETRYABLE_HTTP_CODES = {429, 500, 502, 503, 504}
MAX_ATTEMPTS = 3
DELETE_BATCH_SIZE = 1000
BYTES_PER_GB = 1_000_000_000


class IntegrityError(RuntimeError):
    """Raised when R2 cache signature, inventory, or SHA-256 verification fails."""


@dataclass(frozen=True)
class BucketObject:
    key: str
    size: int
    last_modified: str
    etag: str = ""


@dataclass(frozen=True)
class R2Config:
    bucket: str
    endpoint: str
    access_key: str
    secret_key: str
    hmac_key: str


def configure_stdio() -> None:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")


def warn(message: str) -> None:
    sys.stderr.write(f"::warning::r2-ci-cache: {message}\n")
    sys.stderr.flush()


def fail(message: str) -> int:
    sys.stderr.write(f"::error::r2-ci-cache: {message}\n")
    sys.stderr.flush()
    return 1


def manifest_key_for_target(target: str) -> str:
    return f"{META_PREFIX}manifest-{target}.json"


def sccache_prefix_for_target(target: str) -> str:
    return f"{SCCACHE_KEY_PREFIX}/{target}/"


def ghostty_prefix_for_target(target: str) -> str:
    return f"{GHOSTTY_KEY_PREFIX}/{target}/"


def archive_filename_for_target(target: str) -> str:
    if "windows" in target:
        return "ghostty-vt-static.lib"
    return "libghostty-vt.a"


def normalize_lf(data: bytes) -> bytes:
    return data.replace(b"\r\n", b"\n")


def normalize_etag(raw: str) -> str:
    return raw.strip().strip('"')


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


def read_r2_config(*, require_hmac: bool) -> R2Config | None:
    bucket = os.environ.get("R2_CACHE_BUCKET", "").strip()
    if not bucket:
        return None

    endpoint = os.environ.get("R2_CACHE_ENDPOINT", "").strip().rstrip("/")
    access_key = (
        os.environ.get("R2_CACHE_ACCESS_KEY_ID", "").strip()
        or os.environ.get("AWS_ACCESS_KEY_ID", "").strip()
    )
    secret_key = (
        os.environ.get("R2_CACHE_SECRET_ACCESS_KEY", "").strip()
        or os.environ.get("AWS_SECRET_ACCESS_KEY", "").strip()
    )
    hmac_key = os.environ.get("R2_CACHE_HMAC_KEY", "").strip()

    missing: list[str] = []
    if not endpoint:
        missing.append("R2_CACHE_ENDPOINT")
    if not access_key:
        missing.append("R2_CACHE_ACCESS_KEY_ID")
    if not secret_key:
        missing.append("R2_CACHE_SECRET_ACCESS_KEY")
    if require_hmac and not hmac_key:
        missing.append("R2_CACHE_HMAC_KEY")

    if missing:
        raise IntegrityError(
            f"R2_CACHE_BUCKET is set but required env var(s) are missing: {', '.join(missing)}"
        )

    return R2Config(
        bucket=bucket,
        endpoint=endpoint,
        access_key=access_key,
        secret_key=secret_key,
        hmac_key=hmac_key,
    )


def _hmac_sha256_bytes(key: bytes, message: str) -> bytes:
    return hmac.new(key, message.encode("utf-8"), hashlib.sha256).digest()


def _canonical_json(payload: dict[str, Any]) -> bytes:
    return json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")


def sign_manifest(payload: dict[str, Any], hmac_key: str) -> bytes:
    sig = hmac.new(
        hmac_key.encode("utf-8"), _canonical_json(payload), hashlib.sha256
    ).hexdigest()
    manifest_doc = {"payload": payload, "hmac_sha256": sig}
    return (json.dumps(manifest_doc, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")


def verify_manifest(raw: bytes, expected_target: str, hmac_key: str) -> dict[str, Any]:
    try:
        manifest_doc = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise IntegrityError(f"manifest JSON is malformed: {exc}") from exc

    if not isinstance(manifest_doc, dict):
        raise IntegrityError("manifest root must be a JSON object")

    payload = manifest_doc.get("payload")
    provided_sig = manifest_doc.get("hmac_sha256")
    if not isinstance(payload, dict) or not isinstance(provided_sig, str):
        raise IntegrityError("manifest missing 'payload' object or 'hmac_sha256' string")

    expected_sig = hmac.new(
        hmac_key.encode("utf-8"), _canonical_json(payload), hashlib.sha256
    ).hexdigest()
    if not hmac.compare_digest(provided_sig, expected_sig):
        raise IntegrityError("manifest HMAC-SHA256 signature mismatch (possible tampering)")

    if payload.get("version") != MANIFEST_VERSION:
        raise IntegrityError(f"unsupported manifest version: {payload.get('version')!r}")
    if payload.get("target") != expected_target:
        raise IntegrityError(
            f"manifest target mismatch: expected {expected_target!r}, got {payload.get('target')!r}"
        )
    if not isinstance(payload.get("sccache"), dict) or not isinstance(payload.get("ghostty"), dict):
        raise IntegrityError("manifest missing 'sccache' or 'ghostty' index maps")

    return payload


def verify_inventory(
    target: str,
    sccache_objects: list[BucketObject],
    ghostty_objects: list[BucketObject],
    manifest: dict[str, Any] | None,
) -> None:
    if manifest is None:
        unverified_count = len(sccache_objects) + len(ghostty_objects)
        if unverified_count > 0:
            samples = [o.key for o in (ghostty_objects + sccache_objects)[:5]]
            raise IntegrityError(
                f"no signed manifest for {target}, but {unverified_count} unverified object(s) "
                f"exist in R2 (examples: {', '.join(samples)})"
            )
        return

    sccache_index: dict[str, Any] = manifest["sccache"]
    ghostty_index: dict[str, Any] = manifest["ghostty"]
    mismatches: list[str] = []

    for obj in sccache_objects:
        entry = sccache_index.get(obj.key)
        if not (isinstance(entry, list) and len(entry) == 2):
            mismatches.append(f"unattested sccache object: {obj.key} (size={obj.size}, etag={obj.etag})")
            continue
        expected_etag, expected_size = entry[0], entry[1]
        if not isinstance(expected_etag, str) or not isinstance(expected_size, int):
            mismatches.append(f"malformed manifest entry for {obj.key}")
            continue
        if not hmac.compare_digest(obj.etag, expected_etag) or obj.size != expected_size:
            mismatches.append(
                f"tampered sccache object: {obj.key} "
                f"(expected etag={expected_etag} size={expected_size}, "
                f"actual etag={obj.etag} size={obj.size})"
            )

    for obj in ghostty_objects:
        entry = ghostty_index.get(obj.key)
        if not isinstance(entry, dict):
            mismatches.append(f"unattested libghostty-vt object: {obj.key} (size={obj.size}, etag={obj.etag})")
            continue
        expected_etag = entry.get("etag")
        expected_size = entry.get("size")
        expected_sha = entry.get("sha256")
        if (
            not isinstance(expected_etag, str)
            or not isinstance(expected_size, int)
            or not isinstance(expected_sha, str)
            or len(expected_sha) != 64
        ):
            mismatches.append(f"malformed libghostty-vt manifest entry for {obj.key}")
            continue
        if not hmac.compare_digest(obj.etag, expected_etag) or obj.size != expected_size:
            mismatches.append(
                f"tampered libghostty-vt object: {obj.key} "
                f"(expected etag={expected_etag} size={expected_size}, "
                f"actual etag={obj.etag} size={obj.size})"
            )

    if mismatches:
        preview = "; ".join(mismatches[:8])
        extra = f" (+{len(mismatches) - 8} more)" if len(mismatches) > 8 else ""
        raise IntegrityError(
            f"R2 cache integrity check failed for {target} ({len(mismatches)} mismatch(es)): "
            f"{preview}{extra}"
        )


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

    k_date = _hmac_sha256_bytes(("AWS4" + secret_key).encode("utf-8"), date_stamp)
    k_region = _hmac_sha256_bytes(k_date, region)
    k_service = _hmac_sha256_bytes(k_region, service)
    k_signing = _hmac_sha256_bytes(k_service, "aws4_request")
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
    config: R2Config,
    object_key: str,
    body: bytes = b"",
    query_params: dict[str, str] | None = None,
    extra_headers: dict[str, str] | None = None,
    timeout_secs: int = 60,
) -> tuple[int, bytes]:
    payload_hash = hashlib.sha256(body).hexdigest()

    last_error = ""
    for attempt in range(1, MAX_ATTEMPTS + 1):
        url, headers = _sigv4_sign(
            method,
            config.endpoint,
            config.bucket,
            object_key,
            config.access_key,
            config.secret_key,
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
            etag = ""
            for field in child:
                fname = _strip_xml_ns(field.tag)
                text = (field.text or "").strip()
                if fname == "Key":
                    key = text
                elif fname == "Size" and text:
                    size = int(text)
                elif fname == "LastModified":
                    last_modified = text
                elif fname == "ETag":
                    etag = normalize_etag(text)
            if key:
                objects.append(
                    BucketObject(key=key, size=size, last_modified=last_modified, etag=etag)
                )

    return objects, (next_token if is_truncated else None)


def list_objects(config: R2Config, prefix: str = "") -> list[BucketObject]:
    all_objects: list[BucketObject] = []
    continuation: str | None = None

    while True:
        params: dict[str, str] = {"list-type": "2", "max-keys": "1000"}
        if prefix:
            params["prefix"] = prefix
        if continuation:
            params["continuation-token"] = continuation

        status, body = r2_request("GET", config, "", query_params=params)
        if status != 200:
            detail = body.decode("utf-8", "replace")[:240]
            raise RuntimeError(f"ListObjectsV2(prefix={prefix!r}) returned HTTP {status}: {detail}")

        page, continuation = parse_list_objects_v2(body)
        all_objects.extend(page)
        if not continuation:
            break

    return all_objects


def build_delete_objects_xml(keys: list[str]) -> bytes:
    items = "".join(f"<Object><Key>{xml_escape(key)}</Key></Object>" for key in keys)
    xml = f'<?xml version="1.0" encoding="UTF-8"?><Delete><Quiet>true</Quiet>{items}</Delete>'
    return xml.encode("utf-8")


def delete_objects_batch(config: R2Config, keys: list[str]) -> int:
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
        if obj.key.startswith(f"{SCCACHE_KEY_PREFIX}/"):
            tier = 0
        elif obj.key.startswith(f"{GHOSTTY_KEY_PREFIX}/"):
            tier = 2
        else:
            tier = 1
        return (tier, obj.last_modified, obj.key)

    candidates = [
        obj
        for obj in objects
        if not obj.key.startswith(META_PREFIX) and obj.key not in protect_keys
    ]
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


def fetch_verified_manifest(config: R2Config, target: str) -> dict[str, Any] | None:
    mkey = manifest_key_for_target(target)
    status, body = r2_request("GET", config, mkey)
    if status == 404:
        return None
    if status != 200:
        detail = body.decode("utf-8", "replace")[:240]
        raise IntegrityError(f"GET {mkey} returned HTTP {status}: {detail}")
    return verify_manifest(body, target, config.hmac_key)


def cmd_ghostty_key(args: argparse.Namespace, repo_root: Path) -> int:
    key = compute_ghostty_key(
        repo_root, args.target, args.zig_version, args.optimize, args.deployment_target
    )
    print(key)
    return 0


def cmd_verify_restore(args: argparse.Namespace, repo_root: Path) -> int:
    ghostty_key = compute_ghostty_key(
        repo_root, args.target, args.zig_version, args.optimize, args.deployment_target
    )
    try:
        config = read_r2_config(require_hmac=True)
    except IntegrityError as exc:
        return fail(str(exc))

    if config is None:
        print("R2_CACHE_BUCKET is unset; skipping R2 verification and restore.")
        write_kv_file(args.github_output, {"hit": "false", "key": ghostty_key, "sha256": ""})
        return 0

    try:
        manifest = fetch_verified_manifest(config, args.target)
        sccache_objs = list_objects(config, sccache_prefix_for_target(args.target))
        ghostty_objs = list_objects(config, ghostty_prefix_for_target(args.target))
        verify_inventory(args.target, sccache_objs, ghostty_objs, manifest)
    except (IntegrityError, RuntimeError) as exc:
        return fail(str(exc))

    if manifest is None:
        print(
            f"R2 cold bootstrap verified for {args.target}: no manifest and 0 cached objects."
        )
        write_kv_file(args.github_output, {"hit": "false", "key": ghostty_key, "sha256": ""})
        return 0

    print(
        f"R2 manifest verified for {args.target}: "
        f"{len(sccache_objs)} sccache + {len(ghostty_objs)} libghostty-vt object(s) intact "
        f"(last sealed by commit={manifest.get('commit', '?')[:8]} run={manifest.get('run_id', '?')})"
    )

    present_ghostty = {obj.key for obj in ghostty_objs}
    if ghostty_key not in present_ghostty:
        print(f"R2 libghostty-vt cache miss: {ghostty_key}")
        write_kv_file(args.github_output, {"hit": "false", "key": ghostty_key, "sha256": ""})
        return 0

    expected_entry = manifest["ghostty"][ghostty_key]
    expected_sha256: str = expected_entry["sha256"]
    expected_size: int = expected_entry["size"]

    try:
        status, body = r2_request("GET", config, ghostty_key)
    except Exception as exc:
        return fail(f"failed to download verified libghostty-vt archive {ghostty_key}: {exc}")

    if status != 200:
        return fail(f"GET {ghostty_key} returned unexpected HTTP {status}")

    actual_sha256 = hashlib.sha256(body).hexdigest()
    if len(body) != expected_size or not hmac.compare_digest(actual_sha256, expected_sha256):
        return fail(
            f"libghostty-vt archive SHA-256/size mismatch for {ghostty_key}: "
            f"expected sha256={expected_sha256} size={expected_size}, "
            f"actual sha256={actual_sha256} size={len(body)}"
        )

    archive_name = archive_filename_for_target(args.target)
    install_dir = Path(args.install_dir).resolve()
    install_dir.parent.mkdir(parents=True, exist_ok=True)
    try:
        extract_install_tarball(body, install_dir, archive_name)
    except Exception as exc:
        return fail(f"failed to extract verified archive {ghostty_key}: {exc}")

    print(
        f"R2 libghostty-vt cache hit (SHA-256 verified): {ghostty_key} "
        f"({len(body)} bytes, sha256={actual_sha256[:16]}...) -> {install_dir}"
    )
    write_kv_file(args.github_env, {"LIBGHOSTTY_VT_INSTALL_DIR": str(install_dir)})
    write_kv_file(
        args.github_output,
        {
            "hit": "true",
            "key": ghostty_key,
            "sha256": actual_sha256,
            "install_dir": str(install_dir),
        },
    )
    return 0


def cmd_ghostty_save(args: argparse.Namespace, repo_root: Path) -> int:
    key = compute_ghostty_key(
        repo_root, args.target, args.zig_version, args.optimize, args.deployment_target
    )
    try:
        config = read_r2_config(require_hmac=False)
    except IntegrityError as exc:
        return fail(str(exc))

    if config is None:
        print("R2_CACHE_BUCKET is unset; skipping libghostty-vt save.")
        return 0

    archive_name = archive_filename_for_target(args.target)
    build_dir = Path(args.build_dir)
    if not build_dir.is_absolute():
        build_dir = repo_root / build_dir

    try:
        archive_path, include_dir = locate_ghostty_install(build_dir, archive_name)
        payload = pack_install_tarball(archive_path, include_dir)
        sha256 = hashlib.sha256(payload).hexdigest()
        status, resp = r2_request(
            "PUT",
            config,
            key,
            body=payload,
            extra_headers={"Content-Type": "application/gzip"},
            timeout_secs=120,
        )
    except Exception as exc:
        return fail(f"failed to save libghostty-vt archive {key}: {exc}")

    if status not in (200, 201):
        detail = resp.decode("utf-8", "replace")[:240]
        return fail(f"PUT {key} returned HTTP {status}: {detail}")

    print(f"Saved R2 libghostty-vt cache: {key} ({len(payload)} bytes, sha256={sha256[:16]}...)")
    write_kv_file(args.github_output, {"key": key, "sha256": sha256})
    return 0


def cmd_seal(args: argparse.Namespace) -> int:
    try:
        config = read_r2_config(require_hmac=True)
    except IntegrityError as exc:
        return fail(str(exc))

    if config is None:
        print("R2_CACHE_BUCKET is unset; skipping R2 cache prune and manifest seal.")
        return 0

    max_bytes = int(args.max_gb * BYTES_PER_GB)
    target_bytes = int(args.target_gb * BYTES_PER_GB)
    if max_bytes <= 0 or target_bytes < 0 or target_bytes > max_bytes:
        return fail("--target-gb must satisfy 0 <= target-gb <= max-gb and max-gb > 0")

    protect_keys = {key for key in (args.protect_key or []) if key}
    if args.ghostty_key:
        protect_keys.add(args.ghostty_key)

    try:
        prev_manifest = fetch_verified_manifest(config, args.target)
        sccache_objs = list_objects(config, sccache_prefix_for_target(args.target))
        ghostty_objs = list_objects(config, ghostty_prefix_for_target(args.target))
    except (IntegrityError, RuntimeError) as exc:
        return fail(f"seal pre-read failed: {exc}")

    platform_objects = sccache_objs + ghostty_objs
    total_bytes, evict = plan_evictions(platform_objects, max_bytes, target_bytes, protect_keys)

    evicted_keys: set[str] = set()
    if evict:
        evict_bytes = sum(obj.size for obj in evict)
        if args.dry_run:
            print(
                f"[dry-run] Would prune {len(evict)} objects ({format_gb(evict_bytes)}) "
                f"for {args.target}: {format_gb(total_bytes)} -> {format_gb(total_bytes - evict_bytes)}"
            )
        else:
            try:
                deleted = delete_objects_batch(config, [obj.key for obj in evict])
            except Exception as exc:
                return fail(f"prune delete failed during seal: {exc}")
            evicted_keys = {obj.key for obj in evict}
            print(
                f"Pruned {deleted} objects ({format_gb(evict_bytes)}) for {args.target}: "
                f"{format_gb(total_bytes)} -> {format_gb(total_bytes - evict_bytes)} "
                f"(cap {args.max_gb:.2f} GB)"
            )
    else:
        print(
            f"R2 cache for {args.target} within cap: "
            f"{format_gb(total_bytes)} / {args.max_gb:.2f} GB ({len(platform_objects)} objects)"
        )

    if args.dry_run:
        return 0

    prev_ghostty: dict[str, Any] = prev_manifest["ghostty"] if prev_manifest else {}
    ghostty_index: dict[str, dict[str, Any]] = {}
    for obj in ghostty_objs:
        if obj.key in evicted_keys:
            continue
        if obj.key == args.ghostty_key and args.ghostty_sha256:
            sha256 = args.ghostty_sha256.strip().lower()
        else:
            prev_entry = prev_ghostty.get(obj.key)
            if (
                isinstance(prev_entry, dict)
                and isinstance(prev_entry.get("sha256"), str)
                and prev_entry.get("etag") == obj.etag
                and prev_entry.get("size") == obj.size
            ):
                sha256 = prev_entry["sha256"]
            else:
                return fail(
                    f"refusing to seal libghostty-vt object {obj.key} without known verified SHA-256"
                )
        ghostty_index[obj.key] = {
            "sha256": sha256,
            "etag": obj.etag,
            "size": obj.size,
        }

    sccache_index: dict[str, list[Any]] = {
        obj.key: [obj.etag, obj.size]
        for obj in sccache_objs
        if obj.key not in evicted_keys
    }

    payload: dict[str, Any] = {
        "version": MANIFEST_VERSION,
        "target": args.target,
        "updated_at": datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "commit": args.commit or os.environ.get("GITHUB_SHA", ""),
        "run_id": args.run_id or os.environ.get("GITHUB_RUN_ID", ""),
        "ghostty": ghostty_index,
        "sccache": sccache_index,
    }
    signed_bytes = sign_manifest(payload, config.hmac_key)
    mkey = manifest_key_for_target(args.target)

    try:
        status, resp = r2_request(
            "PUT",
            config,
            mkey,
            body=signed_bytes,
            extra_headers={"Content-Type": "application/json"},
            timeout_secs=60,
        )
    except Exception as exc:
        return fail(f"failed to upload signed manifest {mkey}: {exc}")

    if status not in (200, 201):
        detail = resp.decode("utf-8", "replace")[:240]
        return fail(f"PUT {mkey} returned HTTP {status}: {detail}")

    print(
        f"Sealed signed R2 manifest {mkey}: "
        f"{len(sccache_index)} sccache + {len(ghostty_index)} libghostty-vt object(s) "
        f"({len(signed_bytes)} bytes)"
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

    # Verify HMAC manifest sign/verify and tamper detection.
    secret = "test-hmac-secret-0123456789abcdef"
    sample_sha = "a" * 64
    sample_payload: dict[str, Any] = {
        "version": MANIFEST_VERSION,
        "target": "aarch64-apple-darwin",
        "updated_at": "2026-12-16T10:00:00Z",
        "commit": "deadbeef",
        "run_id": "12345",
        "ghostty": {key_mac: {"sha256": sample_sha, "etag": "e1", "size": 400}},
        "sccache": {
            "sccache/aarch64-apple-darwin/obj1": ["e2", 500],
            "sccache/aarch64-apple-darwin/obj2": ["e3", 600],
        },
    }
    signed = sign_manifest(sample_payload, secret)
    verified = verify_manifest(signed, "aarch64-apple-darwin", secret)
    assert verified["commit"] == "deadbeef"

    # Tampered manifest must fail HMAC verification.
    try:
        verify_manifest(signed.replace(b"deadbeef", b"cafebabe"), "aarch64-apple-darwin", secret)
        raise AssertionError("expected HMAC failure on tampered manifest")
    except IntegrityError:
        pass

    # Wrong target must fail verification.
    try:
        verify_manifest(signed, "x86_64-pc-windows-msvc", secret)
        raise AssertionError("expected target mismatch failure")
    except IntegrityError:
        pass

    # Inventory verification: subset (expired objects) passes; unknown or modified objects fail.
    good_sccache = [BucketObject("sccache/aarch64-apple-darwin/obj1", 500, "2026-12-16T10:00:00Z", "e2")]
    good_ghostty = [BucketObject(key_mac, 400, "2026-12-16T10:00:00Z", "e1")]
    verify_inventory("aarch64-apple-darwin", good_sccache, good_ghostty, verified)
    verify_inventory("aarch64-apple-darwin", [], [], None)  # Cold empty bootstrap passes.

    for bad_sc, bad_gh, m in (
        (good_sccache, [], None),  # Unverified object with missing manifest.
        (good_sccache + [BucketObject("sccache/aarch64-apple-darwin/evil", 10, "", "ex")], good_ghostty, verified),
        ([BucketObject("sccache/aarch64-apple-darwin/obj1", 500, "", "BAD_ETAG")], good_ghostty, verified),
        (good_sccache, [BucketObject(key_mac, 401, "", "e1")], verified),
    ):
        try:
            verify_inventory("aarch64-apple-darwin", bad_sc, bad_gh, m)
            raise AssertionError("expected inventory IntegrityError")
        except IntegrityError:
            pass

    # Verify SigV4 query sorting, ETag XML parsing, and DeleteObjects subresource.
    fixed_ts = datetime.datetime(2026, 12, 16, 10, 0, 0, tzinfo=datetime.timezone.utc)
    empty_hash = hashlib.sha256(b"").hexdigest()
    url_list, _ = _sigv4_sign(
        "GET",
        "https://acct.r2.cloudflarestorage.com",
        "nmd-ci-cache",
        "",
        "AKIAEXAMPLE",
        "SECRETEXAMPLE",
        empty_hash,
        query_params={
            "max-keys": "1000",
            "list-type": "2",
            "prefix": "sccache/aarch64-apple-darwin/",
            "continuation-token": "a/b+c=",
        },
        now=fixed_ts,
    )
    assert url_list == (
        "https://acct.r2.cloudflarestorage.com/nmd-ci-cache"
        "?continuation-token=a%2Fb%2Bc%3D&list-type=2&max-keys=1000"
        "&prefix=sccache%2Faarch64-apple-darwin%2F"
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

    sample_xml = (
        b'<?xml version="1.0" encoding="UTF-8"?>'
        b'<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">'
        b"<IsTruncated>true</IsTruncated>"
        b"<NextContinuationToken>tok-2</NextContinuationToken>"
        b'<Contents><Key>_meta/manifest-aarch64-apple-darwin.json</Key><LastModified>2026-12-01T00:00:00.000Z</LastModified><ETag>"m1"</ETag><Size>900</Size></Contents>'
        b'<Contents><Key>libghostty-vt/old.tar.gz</Key><LastModified>2026-12-01T00:00:00.000Z</LastModified><ETag>"g1"</ETag><Size>400</Size></Contents>'
        b'<Contents><Key>sccache/old-crate</Key><LastModified>2026-12-02T00:00:00.000Z</LastModified><ETag>"s1"</ETag><Size>500</Size></Contents>'
        b'<Contents><Key>sccache/new-crate</Key><LastModified>2026-12-10T00:00:00.000Z</LastModified><ETag>"s2"</ETag><Size>500</Size></Contents>'
        b"</ListBucketResult>"
    )
    objs, token = parse_list_objects_v2(sample_xml)
    assert token == "tok-2" and len(objs) == 4 and objs[1].etag == "g1"

    total, evict = plan_evictions(
        objs, max_bytes=1500, target_bytes=1400, protect_keys={"libghostty-vt/old.tar.gz"}
    )
    assert total == 2300
    assert [o.key for o in evict] == ["sccache/old-crate", "sccache/new-crate"]
    assert all(not o.key.startswith(META_PREFIX) for o in evict)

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

    p_vr = sub.add_parser(
        "verify-restore",
        help="strictly verify R2 HMAC manifest & inventory, then restore verified libghostty-vt",
    )
    add_ghostty_common(p_vr)
    p_vr.add_argument("--install-dir", required=True, help="destination install prefix")
    p_vr.add_argument(
        "--github-env",
        default=os.environ.get("GITHUB_ENV", ""),
        help="path to GITHUB_ENV file",
    )
    p_vr.add_argument(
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
    p_save.add_argument(
        "--github-output",
        default=os.environ.get("GITHUB_OUTPUT", ""),
        help="path to GITHUB_OUTPUT file",
    )

    p_seal = sub.add_parser(
        "seal", help="enforce per-platform R2 size cap and upload HMAC-signed manifest"
    )
    p_seal.add_argument("--target", required=True, help="Rust target triple")
    p_seal.add_argument(
        "--max-gb", type=float, default=3.75, help="trigger cap per platform in GB (default: 3.75)"
    )
    p_seal.add_argument(
        "--target-gb",
        type=float,
        default=3.0,
        help="target usage per platform after pruning in GB (default: 3.0)",
    )
    p_seal.add_argument("--ghostty-key", default="", help="current build's libghostty-vt key")
    p_seal.add_argument(
        "--ghostty-sha256", default="", help="verified SHA-256 of current build's libghostty-vt"
    )
    p_seal.add_argument(
        "--protect-key",
        action="append",
        default=[],
        help="additional object key to protect from pruning",
    )
    p_seal.add_argument("--commit", default="", help="git commit SHA stamped into manifest")
    p_seal.add_argument("--run-id", default="", help="CI run ID stamped into manifest")
    p_seal.add_argument(
        "--dry-run", action="store_true", help="log planned evictions without modifying R2"
    )

    args = parser.parse_args(argv)
    if args.self_test:
        return run_self_test(repo_root)
    if args.command == "ghostty-key":
        return cmd_ghostty_key(args, repo_root)
    if args.command == "verify-restore":
        return cmd_verify_restore(args, repo_root)
    if args.command == "ghostty-save":
        return cmd_ghostty_save(args, repo_root)
    if args.command == "seal":
        return cmd_seal(args)

    parser.print_help()
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
