#!/usr/bin/env python3
"""Generate Windows .ico assets from a square PNG source. Requires Pillow.

Defaults to `assets/windows/app-512.png` (the 944/1024 Windows-proportioned raster) so
regenerating `app.ico` keeps full taskbar sizing instead of macOS HIG padding.
"""

import argparse
from pathlib import Path

from PIL import Image


def main() -> None:
    assets = Path(__file__).resolve().parent.parent / "assets"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--source",
        type=Path,
        default=assets / "windows/app-512.png",
        help="square RGBA PNG source (>= 512px) used to build assets/windows/app.ico",
    )
    args = parser.parse_args()

    with Image.open(args.source) as source:
        if source.width != source.height or source.width < 512:
            raise ValueError("The Windows icon source must be square and at least 512px")
        icon = source.convert("RGBA")
        out_512 = assets / "windows/app-512.png"
        if args.source.resolve() != out_512.resolve():
            icon.resize((512, 512), Image.Resampling.LANCZOS).save(out_512, optimize=True)
        icon.save(
            assets / "windows/app.ico",
            format="ICO",
            sizes=[(size, size) for size in (16, 24, 32, 48, 64, 128, 256)],
        )


if __name__ == "__main__":
    main()
