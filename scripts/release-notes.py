#!/usr/bin/env python3
"""Render release notes for a tag from Conventional Commit subjects.

Reads commits since the previous matching tag and keeps user-visible `feat`,
`fix`, and `perf` entries, formatting them either as Markdown (for GitHub
Releases and v3 JSON feeds) or HTML (for Sparkle's appcast dialog).
"""

import argparse
import html
import re
import subprocess

SECTIONS = [
    ("feat", "Features"),
    ("fix", "Fixes"),
    ("perf", "Performance"),
]

SUBJECT = re.compile(r"^(?P<type>[a-z]+)(?:\((?P<scope>[^)]+)\))?!?: (?P<text>.+)$")


def git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True, encoding="utf-8"
    ).stdout


def previous_tag(tag: str, match: str) -> str | None:
    try:
        return git("describe", "--tags", "--abbrev=0", "--match", match, f"{tag}^").strip()
    except subprocess.CalledProcessError:
        return None


def collect(tag: str, match: str) -> dict[str, list[tuple[str | None, str]]]:
    previous = previous_tag(tag, match)
    revisions = f"{previous}..{tag}" if previous else tag
    subjects = git("log", "--no-merges", "--reverse", "--format=%s", revisions).splitlines()

    groups: dict[str, list[tuple[str | None, str]]] = {kind: [] for kind, _ in SECTIONS}
    for subject in subjects:
        parsed = SUBJECT.match(subject.strip())
        if parsed and parsed["type"] in groups:
            groups[parsed["type"]].append((parsed["scope"], parsed["text"]))
    return groups


def markdown(groups: dict[str, list[tuple[str | None, str]]]) -> str:
    blocks = []
    for kind, title in SECTIONS:
        if not groups[kind]:
            continue
        lines = [f"### {title}", ""]
        for scope, text in groups[kind]:
            lines.append(f"- **{scope}**: {text}" if scope else f"- {text}")
        blocks.append("\n".join(lines))
    return "\n\n".join(blocks)


def to_html(groups: dict[str, list[tuple[str | None, str]]]) -> str:
    blocks = []
    for kind, title in SECTIONS:
        if not groups[kind]:
            continue
        items = []
        for scope, text in groups[kind]:
            escaped = html.escape(text)
            if scope:
                items.append(f"<li><b>{html.escape(scope)}</b>: {escaped}</li>")
            else:
                items.append(f"<li>{escaped}</li>")
        blocks.append(f"<h3>{title}</h3>\n<ul>\n" + "\n".join(items) + "\n</ul>")
    return "\n".join(blocks)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True, help="release tag, for example v3.0.0")
    parser.add_argument(
        "--match", default="v[0-9]*", help="glob naming the previous tag to diff from"
    )
    parser.add_argument("--format", choices=["markdown", "html"], default="markdown")
    args = parser.parse_args()

    groups = collect(args.tag, args.match)
    print(markdown(groups) if args.format == "markdown" else to_html(groups))


if __name__ == "__main__":
    main()
