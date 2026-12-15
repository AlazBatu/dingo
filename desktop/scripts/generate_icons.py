#!/usr/bin/env python3
"""Generate the simple Dingo desktop icons (dark tile + yellow dingo head).

Usage:
    python3 desktop/scripts/generate_icons.py

Requires Pillow. The generated files live in desktop/icons/.
"""

from __future__ import annotations

from pathlib import Path

from PIL import Image, ImageDraw

ICON_DIR = Path(__file__).resolve().parent.parent / "icons"
SCALE = 4

DARK = (26, 27, 32, 255)
DARK_EDGE = (12, 13, 16, 255)
YELLOW = (245, 197, 66, 255)
YELLOW_DEEP = (214, 156, 30, 255)


def draw_icon(size: int) -> Image.Image:
    canvas = size * SCALE
    image = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    draw = ImageDraw.Draw(image)

    radius = int(canvas * 0.22)
    draw.rounded_rectangle(
        (0, 0, canvas - 1, canvas - 1),
        radius=radius,
        fill=DARK,
        outline=DARK_EDGE,
        width=max(1, canvas // 64),
    )

    # Ears: two upright triangles with a darker inner edge.
    ear_y = int(canvas * 0.20)
    ear_h = int(canvas * 0.30)
    draw.polygon(
        (
            (int(canvas * 0.22), ear_y + ear_h),
            (int(canvas * 0.30), ear_y),
            (int(canvas * 0.43), ear_y + ear_h),
        ),
        fill=YELLOW,
    )
    draw.polygon(
        (
            (int(canvas * 0.57), ear_y + ear_h),
            (int(canvas * 0.70), ear_y),
            (int(canvas * 0.78), ear_y + ear_h),
        ),
        fill=YELLOW,
    )
    draw.polygon(
        (
            (int(canvas * 0.29), ear_y + ear_h - int(canvas * 0.02)),
            (int(canvas * 0.31), ear_y + int(canvas * 0.06)),
            (int(canvas * 0.38), ear_y + ear_h - int(canvas * 0.02)),
        ),
        fill=YELLOW_DEEP,
    )
    draw.polygon(
        (
            (int(canvas * 0.62), ear_y + ear_h - int(canvas * 0.02)),
            (int(canvas * 0.69), ear_y + int(canvas * 0.06)),
            (int(canvas * 0.71), ear_y + ear_h - int(canvas * 0.02)),
        ),
        fill=YELLOW_DEEP,
    )

    # Head.
    head = (
        int(canvas * 0.20),
        int(canvas * 0.34),
        int(canvas * 0.80),
        int(canvas * 0.84),
    )
    draw.ellipse(head, fill=YELLOW)

    # Muzzle.
    muzzle = (
        int(canvas * 0.32),
        int(canvas * 0.58),
        int(canvas * 0.68),
        int(canvas * 0.82),
    )
    draw.ellipse(muzzle, fill=(255, 232, 160, 255))

    # Eyes.
    eye_r = int(canvas * 0.045)
    for cx in (int(canvas * 0.38), int(canvas * 0.62)):
        cy = int(canvas * 0.55)
        draw.ellipse((cx - eye_r, cy - eye_r, cx + eye_r, cy + eye_r), fill=DARK)

    # Nose.
    nose_w = int(canvas * 0.075)
    nose_h = int(canvas * 0.055)
    nx = int(canvas * 0.5)
    ny = int(canvas * 0.69)
    draw.rounded_rectangle(
        (nx - nose_w, ny - nose_h, nx + nose_w, ny + nose_h),
        radius=nose_h,
        fill=DARK_EDGE,
    )

    return image.resize((size, size), Image.Resampling.LANCZOS)


def main() -> None:
    ICON_DIR.mkdir(parents=True, exist_ok=True)
    outputs = {
        "32x32.png": 32,
        "128x128.png": 128,
        "128x128@2x.png": 256,
        "256x256.png": 256,
        "icon.png": 512,
    }
    for name, size in outputs.items():
        draw_icon(size).save(ICON_DIR / name)
        print(f"wrote {ICON_DIR / name} ({size}x{size})")


if __name__ == "__main__":
    main()
