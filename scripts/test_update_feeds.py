#!/usr/bin/env python3
"""Unit tests for Sparkle appcast, v3 JSON feed, and release version scripts."""

import importlib.util
import json
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent


def load_module(filename: str, module_name: str):
    spec = importlib.util.spec_from_file_location(module_name, SCRIPTS_DIR / filename)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


update_appcast = load_module("update-appcast.py", "update_appcast")
update_v3_feed = load_module("update-v3-feed.py", "update_v3_feed")
resolve_version = load_module("resolve-release-version.py", "resolve_version")

SAMPLE_SHA_WIN = "a" * 64
SAMPLE_SHA_LINUX = "b" * 64


class AppcastTests(unittest.TestCase):
    def test_writes_dmg_enclosure_orders_versions_and_bounds_channels(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            appcast = Path(tmp) / "appcast.xml"

            update_appcast.update_appcast(
                appcast_path=str(appcast),
                label="v3.0.0",
                bundle_version="1765000100",
                channel="",
                url="https://niumaterm-downloads.f32.io/v3.0.0/NiumaTerm-macos-arm64-v3.0.0.dmg",
                page_url="https://github.com/f32y/NiumaTerm/releases/tag/v3.0.0",
                length="45678901",
                signature="ed25519-sig-stable",
                notes_html="<h3>Features</h3><ul><li>New UI</li></ul>",
            )
            update_appcast.update_appcast(
                appcast_path=str(appcast),
                label="nightly-20261207-abc1234",
                bundle_version="1765000200",
                channel="nightly",
                url="https://niumaterm-downloads.f32.io/nightly-20261207-abc1234/NiumaTerm-macos-arm64-nightly-20261207-abc1234.dmg",
                page_url="https://github.com/f32y/NiumaTerm/releases/tag/nightly-20261207-abc1234",
                length="45678999",
                signature="ed25519-sig-nightly",
            )
            # Rebuilding the same bundle_version replaces the entry instead of duplicating it.
            update_appcast.update_appcast(
                appcast_path=str(appcast),
                label="nightly-20261207-abc1234",
                bundle_version="1765000200",
                channel="nightly",
                url="https://niumaterm-downloads.f32.io/nightly-20261207-abc1234/NiumaTerm-macos-arm64-nightly-20261207-abc1234.dmg",
                page_url="https://github.com/f32y/NiumaTerm/releases/tag/nightly-20261207-abc1234",
                length="45679000",
                signature="ed25519-sig-nightly-v2",
            )

            tree = ET.parse(appcast)
            items = tree.getroot().find("channel").findall("item")
            self.assertEqual(len(items), 2)

            # Sorted newest bundle version first.
            first_ver = items[0].find(update_appcast.sparkle_tag("version")).text
            second_ver = items[1].find(update_appcast.sparkle_tag("version")).text
            self.assertEqual(first_ver, "1765000200")
            self.assertEqual(second_ver, "1765000100")

            # Nightly item declares sparkle:channel=nightly; stable omits it for v1 compatibility.
            self.assertEqual(update_appcast.item_channel(items[0]), "nightly")
            self.assertIsNone(update_appcast.item_channel(items[1]))

            # Enclosures point directly to .dmg files with updated EdDSA signature.
            enclosure_nightly = items[0].find("enclosure")
            self.assertTrue(enclosure_nightly.attrib["url"].endswith(".dmg"))
            self.assertEqual(
                enclosure_nightly.attrib[update_appcast.sparkle_tag("edSignature")],
                "ed25519-sig-nightly-v2",
            )
            self.assertEqual(items[1].find(update_appcast.sparkle_tag("shortVersionString")).text, "3.0.0")


class V3FeedTests(unittest.TestCase):
    def test_merges_targets_for_same_release_and_replaces_on_new_version(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            feed = Path(tmp) / "v3" / "stable.json"

            update_v3_feed.update_v3_feed(
                feed_path=str(feed),
                version="3.0.1",
                tag="v3.0.1",
                target="windows-x86_64",
                asset="NiumaTerm-windows-x86_64-v3.0.1.zip",
                sha256=SAMPLE_SHA_WIN.upper(),
                size=12345678,
                release_notes="### Fixes\n\n- Improved updater",
            )
            update_v3_feed.update_v3_feed(
                feed_path=str(feed),
                version="3.0.1",
                tag="v3.0.1",
                target="linux-x86_64",
                asset="NiumaTerm-linux-x86_64-v3.0.1.AppImage",
                sha256=SAMPLE_SHA_LINUX,
                size=22345678,
            )

            data = json.loads(feed.read_text(encoding="utf-8"))
            self.assertEqual(data["version"], "3.0.1")
            self.assertEqual(data["tag"], "v3.0.1")
            self.assertEqual(data["releaseNotes"], "### Fixes\n\n- Improved updater")
            self.assertEqual(
                data["targets"]["windows-x86_64"],
                {
                    "url": "https://niumaterm-downloads.f32.io/v3.0.1/NiumaTerm-windows-x86_64-v3.0.1.zip",
                    "sha256": SAMPLE_SHA_WIN,
                    "size": 12345678,
                },
            )
            self.assertIn("linux-x86_64", data["targets"])

            # Publishing a newer release resets the targets map cleanly.
            update_v3_feed.update_v3_feed(
                feed_path=str(feed),
                version="3.0.2",
                tag="v3.0.2",
                target="windows-x86_64",
                asset="NiumaTerm-windows-x86_64-v3.0.2.zip",
                sha256=SAMPLE_SHA_WIN,
                size=12345999,
            )
            newer = json.loads(feed.read_text(encoding="utf-8"))
            self.assertEqual(newer["version"], "3.0.2")
            self.assertEqual(list(newer["targets"].keys()), ["windows-x86_64"])

    def test_rejects_bad_sha_and_invalid_semver(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            feed = Path(tmp) / "stable.json"
            with self.assertRaises(ValueError):
                update_v3_feed.update_v3_feed(
                    feed_path=str(feed),
                    version="not-semver",
                    tag="v3.0.1",
                    target="windows-x86_64",
                    asset="NiumaTerm.zip",
                    sha256=SAMPLE_SHA_WIN,
                    size=100,
                )
            with self.assertRaises(ValueError):
                update_v3_feed.update_v3_feed(
                    feed_path=str(feed),
                    version="3.0.1",
                    tag="v3.0.1",
                    target="windows-x86_64",
                    asset="NiumaTerm.zip",
                    sha256="short",
                    size=100,
                )


class VersionResolverTests(unittest.TestCase):
    def test_nightly_semver_advances_above_prerelease_and_stable(self) -> None:
        self.assertEqual(
            resolve_version.compute_nightly_version("3.0.0-alpha.0", "20261207", 1765110000),
            "3.0.0-nightly.20261207.1765110000",
        )
        self.assertEqual(
            resolve_version.compute_nightly_version("3.0.0", "20261207", 1765110000),
            "3.0.1-nightly.20261207.1765110000",
        )
        self.assertEqual(
            resolve_version.normalize_stable_tag("v3.1.2"),
            ("v3.1.2", "3.1.2"),
        )


if __name__ == "__main__":
    unittest.main()
