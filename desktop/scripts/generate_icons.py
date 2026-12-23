#!/usr/bin/env python3
"""Render desktop/icons/ from dingo.svg and dingo-small.svg.

The logo is Alpha on a bright tile; the web UI draws the same mark with `dingoFaces` in
crates/dingo-cli/src/web/index.html. The small one has heavier glasses and is used
at 24 px and below. Requires Pillow, Playwright with Chromium, and macOS for the .icns.
"""

import io
import subprocess
import tempfile
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

ICONS = Path(__file__).resolve().parent.parent / "icons"
SIZE = 1024
ICO = (16, 24, 32, 48, 64, 256)


def render(page, svg, inset, shadow):
    """`inset` is the empty margin as a share of the canvas; negative fills it edge to edge."""
    edge = SIZE * inset
    effect = "filter:drop-shadow(0 12px 16px rgb(0 0 0/.32));" if shadow else ""
    page.set_content(
        f"<style>body{{margin:0;background:transparent}}svg{{position:absolute;left:{edge}px;"
        f"top:{edge * (0.94 if shadow else 1)}px;width:{SIZE - 2 * edge}px;"
        f"height:{SIZE - 2 * edge}px;{effect}}}</style>{svg}"
    )
    return Image.open(io.BytesIO(page.screenshot(omit_background=True))).convert("RGBA")


def main():
    large = (ICONS / "dingo.svg").read_text()
    small = (ICONS / "dingo-small.svg").read_text()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch()
        page = browser.new_page(viewport={"width": SIZE, "height": SIZE})
        dock = render(page, large, 0.075, True)
        tile = render(page, large, -0.031, False)
        tiny = render(page, small, -0.031, False)
        browser.close()

    def at(size):
        source = tiny if size <= 24 else tile if size <= 110 else dock
        return source.resize((size, size), Image.LANCZOS)

    for path in sorted(ICONS.glob("*.png")):
        at(Image.open(path).size[0]).save(path, optimize=True)
    at(256).save(
        ICONS / "icon.ico",
        sizes=[(n, n) for n in ICO],
        append_images=[at(n) for n in ICO[:-1]],
    )
    with tempfile.TemporaryDirectory() as tmp:
        iconset = Path(tmp) / "dingo.iconset"
        iconset.mkdir()
        for size in (16, 32, 128, 256, 512):
            at(size).save(iconset / f"icon_{size}x{size}.png")
            at(size * 2).save(iconset / f"icon_{size}x{size}@2x.png")
        subprocess.run(
            ["iconutil", "-c", "icns", str(iconset), "-o", str(ICONS / "icon.icns")],
            check=True,
        )


if __name__ == "__main__":
    main()
