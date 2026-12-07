#!/usr/bin/env python3
"""Prepend or replace one release item in the Sparkle appcast RSS feed.

Sparkle reads one `<item>` per published macOS build ordered by
`<sparkle:version>` (`CFBundleVersion`). Each enclosure points directly to the
signed `.dmg` on `niumaterm-downloads.f32.io` with its EdDSA signature.
Rebuilding a commit replaces its existing item instead of duplicating it.
"""

import argparse
import email.utils
import os
import xml.etree.ElementTree as ET
from datetime import datetime, timezone

SPARKLE = "http://www.andymatuschak.org/xml-namespaces/sparkle"
ET.register_namespace("sparkle", SPARKLE)

# Keep recent builds per channel so offline machines still find an upgrade path
# without letting the appcast file grow unbounded.
KEEP_PER_CHANNEL = 10

SKELETON = f"""<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="{SPARKLE}">
  <channel>
    <title>NiumaTerm</title>
    <link>https://github.com/f32y/NiumaTerm</link>
    <description>NiumaTerm updates</description>
  </channel>
</rss>
"""


def sparkle_tag(name: str) -> str:
    return f"{{{SPARKLE}}}{name}"


def item_channel(item: ET.Element) -> str | None:
    node = item.find(sparkle_tag("channel"))
    return node.text if node is not None else None


def build_item(
    *,
    label: str,
    bundle_version: str,
    channel: str,
    url: str,
    page_url: str,
    length: str,
    signature: str,
    minimum_system: str,
    notes_html: str,
) -> ET.Element:
    short = label.removeprefix("v")

    item = ET.Element("item")
    ET.SubElement(item, "title").text = label
    ET.SubElement(item, "link").text = page_url
    ET.SubElement(item, "pubDate").text = email.utils.format_datetime(
        datetime.now(timezone.utc)
    )
    if notes_html:
        ET.SubElement(item, "description").text = notes_html
    if channel:
        ET.SubElement(item, sparkle_tag("channel")).text = channel
    ET.SubElement(item, sparkle_tag("version")).text = bundle_version
    ET.SubElement(item, sparkle_tag("shortVersionString")).text = short
    ET.SubElement(item, sparkle_tag("minimumSystemVersion")).text = minimum_system
    ET.SubElement(
        item,
        "enclosure",
        {
            "url": url,
            "type": "application/octet-stream",
            "length": length,
            sparkle_tag("edSignature"): signature,
        },
    )
    return item


def update_appcast(
    *,
    appcast_path: str,
    label: str,
    bundle_version: str,
    channel: str,
    url: str,
    page_url: str,
    length: str,
    signature: str,
    minimum_system: str = "13.0",
    notes_html: str = "",
) -> None:
    int(bundle_version)
    if int(length) <= 0:
        raise ValueError(f"enclosure length must be positive, got {length!r}")
    if not signature.strip():
        raise ValueError("EdDSA signature must not be empty")

    if os.path.exists(appcast_path):
        tree = ET.parse(appcast_path)
    else:
        tree = ET.ElementTree(ET.fromstring(SKELETON))

    channel_node = tree.getroot().find("channel")
    if channel_node is None:
        raise ValueError("appcast XML is missing <channel>")

    for existing in list(channel_node.findall("item")):
        version_node = existing.find(sparkle_tag("version"))
        if version_node is not None and version_node.text == bundle_version:
            channel_node.remove(existing)

    items = list(channel_node.findall("item"))
    for existing in items:
        channel_node.remove(existing)

    items.append(
        build_item(
            label=label,
            bundle_version=bundle_version,
            channel=channel,
            url=url,
            page_url=page_url,
            length=length,
            signature=signature.strip(),
            minimum_system=minimum_system,
            notes_html=notes_html.strip(),
        )
    )
    items.sort(
        key=lambda node: int(node.find(sparkle_tag("version")).text),  # type: ignore[union-attr]
        reverse=True,
    )

    kept: dict[str | None, int] = {}
    for item in items:
        name = item_channel(item)
        count = kept.get(name, 0)
        if count < KEEP_PER_CHANNEL:
            kept[name] = count + 1
            channel_node.append(item)

    parent = os.path.dirname(os.path.abspath(appcast_path))
    if parent:
        os.makedirs(parent, exist_ok=True)
    ET.indent(tree, space="  ")
    tree.write(appcast_path, encoding="utf-8", xml_declaration=True)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--appcast", required=True, help="appcast XML path to update")
    parser.add_argument("--label", required=True, help="release tag (v3.0.0 or nightly-...)")
    parser.add_argument(
        "--bundle-version", required=True, help="monotonic CFBundleVersion integer"
    )
    parser.add_argument("--channel", default="", help="empty for stable, 'nightly' for nightly")
    parser.add_argument("--url", required=True, help="download URL of the signed .dmg")
    parser.add_argument("--page-url", required=True, help="GitHub release page URL")
    parser.add_argument("--length", required=True, help="file size in bytes")
    parser.add_argument("--signature", required=True, help="Sparkle EdDSA signature")
    parser.add_argument("--minimum-system", default="13.0")
    parser.add_argument("--notes-file", default="", help="optional HTML release notes file")
    return parser.parse_args()


def main() -> None:
    args = parse_args()
    notes_html = ""
    if args.notes_file and os.path.exists(args.notes_file):
        with open(args.notes_file, encoding="utf-8") as handle:
            notes_html = handle.read()

    update_appcast(
        appcast_path=args.appcast,
        label=args.label,
        bundle_version=args.bundle_version,
        channel=args.channel,
        url=args.url,
        page_url=args.page_url,
        length=args.length,
        signature=args.signature,
        minimum_system=args.minimum_system,
        notes_html=notes_html,
    )


if __name__ == "__main__":
    main()
