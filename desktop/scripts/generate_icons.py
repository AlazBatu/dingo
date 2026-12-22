#!/usr/bin/env python3
"""Generate the Dingo desktop app icon set (PNG, ICNS, ICO).

Renders the Style E Alpha Dingo mark (warm gold peeking Dingo hood and pointed
ears tilted -6deg with cream face and capsule eyes inside a warm dark squircle).
macOS Dock / ICNS outputs follow the Apple Big Sur+ HIG 824/1024 grid with soft
drop shadow so the icon sits at the same visual size as native apps.

Run from anywhere:

    python3 desktop/scripts/generate_icons.py

Requires Pillow. On macOS the generated `icon.icns` can also be verified with
`iconutil -c iconset desktop/icons/icon.icns`.
"""

from __future__ import annotations

import math
import re
import struct
from io import BytesIO
from pathlib import Path

from PIL import Image, ImageChops, ImageDraw, ImageFilter

ICON_DIR = Path(__file__).resolve().parent.parent / "icons"
BASE = 2048  # Supersampled master, downsampled to every requested size.
GRID = 64.0

# Exact Style E Alpha Dingo paths in 64x64 viewBox space.
EAR_L_PATH = "M14.5 32.5 C12.4 23.2 12.2 11.8 16.4 8.6 C19.1 6.5 23.2 11.4 26.6 21.6 Z"
EAR_L_INNER_PATH = "M17.5 25 C16.5 19.6 16.7 14.8 18.3 13.4 C19.6 12.2 21.6 15.2 23 21.2 Z"
EAR_R_PATH = "M49.5 32.5 C51.6 23.2 51.8 11.8 47.6 8.6 C44.9 6.5 40.8 11.4 37.4 21.6 Z"
EAR_R_INNER_PATH = "M46.5 25 C47.5 19.6 47.3 14.8 45.7 13.4 C44.4 12.2 42.4 15.2 41 21.2 Z"
HOOD_PATH = (
    "M12 31 C12 20.5 20.8 17.2 32 17.2 C43.2 17.2 52 20.5 52 31 "
    "C53.4 42 50 54 44 58 L20 58 C14 54 10.6 42 12 31 Z"
)
FACE_PATH = (
    "M16.5 35.5 C16.5 26.8 23.2 24.4 32 24.4 C40.8 24.4 47.5 26.8 47.5 35.5 "
    "C48.2 44.8 44.5 53.5 39.2 56.8 L24.8 56.8 C19.5 53.5 15.8 44.8 16.5 35.5 Z"
)

BG_TOP = (56, 48, 33, 255)      # #383021 warm dark tile top
BG_BOTTOM = (34, 29, 21, 255)   # #221d15 warm dark tile bottom
GOLD = (242, 180, 60, 255)      # #f2b43c Alpha gold
EAR_INNER = (17, 19, 22, 51)    # rgba(17, 19, 22, 0.20)
CREAM = (247, 243, 234, 255)    # #f7f3ea warm cream face
INK = (17, 19, 22, 255)         # #111316 capsule eyes

PNG_SIZES = {
    "32x32.png": 32,
    "128x128.png": 128,
    "128x128@2x.png": 256,
    "256x256.png": 256,
    "icon.png": 1024,
}

# Tauri/Windows Store tile logos (full-bleed square framing).
STORE_LOGOS = {
    "Square30x30Logo.png": 30,
    "Square44x44Logo.png": 44,
    "Square71x71Logo.png": 71,
    "Square89x89Logo.png": 89,
    "Square107x107Logo.png": 107,
    "Square142x142Logo.png": 142,
    "Square150x150Logo.png": 150,
    "Square284x284Logo.png": 284,
    "Square310x310Logo.png": 310,
    "StoreLogo.png": 50,
}

ICNS_TYPES = [
    (b"icp4", 16),
    (b"icp5", 32),
    (b"icp6", 64),
    (b"ic07", 128),
    (b"ic08", 256),
    (b"ic09", 512),
    (b"ic10", 1024),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic13", 256),
    (b"ic14", 512),
]


def _tokens(path: str) -> list[str]:
    return re.findall(r"[MLQCZ]|-?\d*\.?\d+", path)


def _subpaths(path: str) -> list[list[tuple[float, float]]]:
    tokens = _tokens(path)
    index = 0
    current = (0.0, 0.0)
    subpaths: list[list[tuple[float, float]]] = []
    points: list[tuple[float, float]] = []
    command = ""

    def number() -> float:
        nonlocal index
        value = float(tokens[index])
        index += 1
        return value

    def quad(p0: tuple[float, float], p1: tuple[float, float], p2: tuple[float, float]) -> None:
        steps = 24
        for step in range(1, steps + 1):
            t = step / steps
            mt = 1.0 - t
            x = mt * mt * p0[0] + 2 * mt * t * p1[0] + t * t * p2[0]
            y = mt * mt * p0[1] + 2 * mt * t * p1[1] + t * t * p2[1]
            points.append((x, y))

    def cubic(
        p0: tuple[float, float],
        p1: tuple[float, float],
        p2: tuple[float, float],
        p3: tuple[float, float],
    ) -> None:
        steps = 32
        for step in range(1, steps + 1):
            t = step / steps
            mt = 1.0 - t
            x = (
                mt * mt * mt * p0[0]
                + 3 * mt * mt * t * p1[0]
                + 3 * mt * t * t * p2[0]
                + t * t * t * p3[0]
            )
            y = (
                mt * mt * mt * p0[1]
                + 3 * mt * mt * t * p1[1]
                + 3 * mt * t * t * p2[1]
                + t * t * t * p3[1]
            )
            points.append((x, y))

    while index < len(tokens):
        token = tokens[index]
        if token in ("M", "L", "Q", "C", "Z"):
            command = token
            index += 1
            if command == "Z":
                if points:
                    subpaths.append(points)
                    points = []
                continue
        if command == "M":
            x, y = number(), number()
            if points:
                subpaths.append(points)
            points = [(x, y)]
            current = (x, y)
            command = "L"
        elif command == "L":
            x, y = number(), number()
            current = (x, y)
            points.append(current)
        elif command == "Q":
            cx, cy, x, y = number(), number(), number(), number()
            quad(current, (cx, cy), (x, y))
            current = (x, y)
        elif command == "C":
            c1x, c1y, c2x, c2y, x, y = (
                number(), number(), number(), number(), number(), number()
            )
            cubic(current, (c1x, c1y), (c2x, c2y), (x, y))
            current = (x, y)
        else:
            raise ValueError(f"Unsupported path command {command!r}")

    if points:
        subpaths.append(points)
    return subpaths


def _rounded_rect_points(x: float, y: float, w: float, h: float, r: float) -> list[tuple[float, float]]:
    pts: list[tuple[float, float]] = []
    segs = 12
    corners = [
        (x + w - r, y + r, -math.pi / 2, 0.0),
        (x + w - r, y + h - r, 0.0, math.pi / 2),
        (x + r, y + h - r, math.pi / 2, math.pi),
        (x + r, y + r, math.pi, 3 * math.pi / 2),
    ]
    for cx, cy, start, end in corners:
        for i in range(segs + 1):
            a = start + (end - start) * (i / segs)
            pts.append((cx + r * math.cos(a), cy + r * math.sin(a)))
    return pts


def _vertical_gradient(width: int, height: int, top: tuple[int, ...], bottom: tuple[int, ...]) -> Image.Image:
    strip = Image.new("RGBA", (1, height))
    pixels = strip.load()
    for y in range(height):
        t = y / max(1, height - 1)
        pixels[0, y] = tuple(
            round(top[channel] + (bottom[channel] - top[channel]) * t) for channel in range(4)
        )
    return strip.resize((width, height), Image.Resampling.NEAREST)


def _pose_transform(point: tuple[float, float], origin_x: float, origin_y: float, tile: float) -> tuple[float, float]:
    """Match SVG: translate(32 42) rotate(-6) scale(1.16) translate(-32 -37) mapped into tile."""
    x, y = point[0] - 32.0, point[1] - 37.0
    x *= 1.16
    y *= 1.16
    ang = math.radians(-6.0)
    ca, sa = math.cos(ang), math.sin(ang)
    rx = x * ca - y * sa + 32.0
    ry = x * sa + y * ca + 42.0
    scale = tile / GRID
    return (origin_x + rx * scale, origin_y + ry * scale)


def _draw_poly_layer(
    base: Image.Image,
    polygons: list[list[tuple[float, float]]],
    color: tuple[int, int, int, int],
) -> None:
    layer = Image.new("RGBA", base.size, (0, 0, 0, 0))
    draw = ImageDraw.Draw(layer)
    for poly in polygons:
        draw.polygon(poly, fill=color)
    base.alpha_composite(layer)


def render_master(macos_hig: bool = True) -> Image.Image:
    """Render 2048x2048 master icon. macos_hig uses Apple's 824/1024 Dock grid."""
    image = Image.new("RGBA", (BASE, BASE), (0, 0, 0, 0))

    if macos_hig:
        margin = round(BASE * 100 / 1024)  # 200px at 2048px -> 824x824 tile at 1024px.
    else:
        margin = 0
    tile = BASE - 2 * margin
    x0, y0 = margin, margin
    x1, y1 = margin + tile - 1, margin + tile - 1
    corner = round(tile * 0.2237)

    # Squircle alpha mask.
    shape = Image.new("L", (BASE, BASE), 0)
    ImageDraw.Draw(shape).rounded_rectangle((x0, y0, x1, y1), radius=corner, fill=255)

    # Soft macOS Dock drop shadow underneath the squircle.
    if macos_hig:
        shadow_mask = Image.new("L", (BASE, BASE), 0)
        ImageDraw.Draw(shadow_mask).rounded_rectangle(
            (x0, y0 + 24, x1, y1 + 24), radius=corner, fill=88
        )
        shadow_mask = shadow_mask.filter(ImageFilter.GaussianBlur(radius=32))
        shadow = Image.new("RGBA", (BASE, BASE), (0, 0, 0, 0))
        shadow.putalpha(shadow_mask)
        image.alpha_composite(shadow)

    # Tile background gradient + subtle top specular sheen, clipped to squircle.
    tile_content = Image.new("RGBA", (BASE, BASE), (0, 0, 0, 0))
    grad = _vertical_gradient(tile, tile, BG_TOP, BG_BOTTOM)
    tile_content.paste(grad, (x0, y0))

    highlight_h = int(tile * 0.42)
    h_strip = Image.new("RGBA", (1, highlight_h))
    h_px = h_strip.load()
    for y in range(highlight_h):
        t = y / max(1, highlight_h - 1)
        alpha = round(22 * (1.0 - t) ** 1.8)
        h_px[0, y] = (255, 240, 200, alpha)
    h_layer = Image.new("RGBA", (BASE, BASE), (0, 0, 0, 0))
    h_layer.paste(h_strip.resize((tile, highlight_h), Image.Resampling.NEAREST), (x0, y0))
    tile_content.alpha_composite(h_layer)

    # Draw Style E Alpha Dingo in exact SVG z-order inside the squircle.
    xf = lambda p: _pose_transform(p, float(x0), float(y0), float(tile))
    for path_data, color in [
        (EAR_L_PATH, GOLD),
        (EAR_L_INNER_PATH, EAR_INNER),
        (EAR_R_PATH, GOLD),
        (EAR_R_INNER_PATH, EAR_INNER),
        (HOOD_PATH, GOLD),
        (FACE_PATH, CREAM),
    ]:
        polys = [[xf(pt) for pt in sub] for sub in _subpaths(path_data)]
        _draw_poly_layer(tile_content, polys, color)

    eye_l = [xf(pt) for pt in _rounded_rect_points(23.4, 33.6, 5.0, 10.2, 2.5)]
    eye_r = [xf(pt) for pt in _rounded_rect_points(35.6, 33.6, 5.0, 10.2, 2.5)]
    _draw_poly_layer(tile_content, [eye_l, eye_r], INK)

    # Clip character artwork strictly to the squircle shape.
    clipped = Image.composite(tile_content, Image.new("RGBA", (BASE, BASE), (0, 0, 0, 0)), shape)
    image.alpha_composite(clipped)

    # Crisp subtle inner bevel highlight around the squircle rim.
    edge = Image.new("L", (BASE, BASE), 0)
    stroke_w = max(2, round(tile * 0.008))
    inset = stroke_w // 2 + 2
    ImageDraw.Draw(edge).rounded_rectangle(
        (x0 + inset, y0 + inset, x1 - inset, y1 - inset),
        radius=max(1, corner - inset),
        outline=36,
        width=stroke_w,
    )
    edge_alpha = ImageChops.multiply(edge, shape)
    border = Image.merge("RGBA", (
        Image.new("L", (BASE, BASE), 255),
        Image.new("L", (BASE, BASE), 255),
        Image.new("L", (BASE, BASE), 255),
        edge_alpha,
    ))
    image.alpha_composite(border)
    return image


def write_icns(master: Image.Image, path: Path) -> None:
    entries: list[bytes] = []
    cache: dict[int, bytes] = {}

    for icon_type, size in ICNS_TYPES:
        if size not in cache:
            buffer = BytesIO()
            master.resize((size, size), Image.Resampling.LANCZOS).save(buffer, format="PNG")
            cache[size] = buffer.getvalue()
        payload = cache[size]
        entries.append(icon_type + struct.pack(">I", 8 + len(payload)) + payload)
    body = b"".join(entries)
    path.write_bytes(b"icns" + struct.pack(">I", 8 + len(body)) + body)


def main() -> None:
    ICON_DIR.mkdir(parents=True, exist_ok=True)
    macos_master = render_master(macos_hig=True)
    store_master = render_master(macos_hig=False)

    for name, size in PNG_SIZES.items():
        macos_master.resize((size, size), Image.Resampling.LANCZOS).save(ICON_DIR / name)
        print(f"wrote {ICON_DIR / name} ({size}x{size})")

    for name, size in STORE_LOGOS.items():
        store_master.resize((size, size), Image.Resampling.LANCZOS).save(ICON_DIR / name)
        print(f"wrote {ICON_DIR / name} ({size}x{size})")

    write_icns(macos_master, ICON_DIR / "icon.icns")
    print(f"wrote {ICON_DIR / 'icon.icns'} (icns)")

    ico_sizes = [16, 24, 32, 48, 64, 128, 256]
    store_master.resize((256, 256), Image.Resampling.LANCZOS).save(
        ICON_DIR / "icon.ico", format="ICO", sizes=[(s, s) for s in ico_sizes]
    )
    print(f"wrote {ICON_DIR / 'icon.ico'} ({', '.join(str(s) for s in ico_sizes)})")


if __name__ == "__main__":
    main()
