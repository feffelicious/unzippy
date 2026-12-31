#!/usr/bin/env python3
"""Generate crisp multi-resolution Unzippy brand icons using only Python stdlib.

Outputs:
  packaging/assets/unzippy.ico       (16, 32, 48, 256 PNG-in-ICO)
  packaging/assets/unzippy_512.png
  packaging/assets/unzippy_1024.png
"""
from __future__ import annotations

import math
import struct
import zlib
from pathlib import Path


def _png_chunk(tag: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(tag + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)


def _encode_png(width: int, height: int, rgba: bytearray) -> bytes:
    raw = bytearray()
    stride = width * 4
    for y in range(height):
        raw.append(0)  # filter type None
        row = y * stride
        raw.extend(rgba[row : row + stride])
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=9)
    return b"\x89PNG\r\n\x1a\n" + _png_chunk(b"IHDR", ihdr) + _png_chunk(b"IDAT", idat) + _png_chunk(b"IEND", b"")


def _clamp01(x: float) -> float:
    return 0.0 if x < 0.0 else (1.0 if x > 1.0 else x)


def _smoothstep(edge0: float, edge1: float, x: float) -> float:
    t = _clamp01((x - edge0) / (edge1 - edge0))
    return t * t * (3.0 - 2.0 * t)


def _rounded_rect_sdf(px: float, py: float, half: float, radius: float) -> float:
    qx = abs(px) - (half - radius)
    qy = abs(py) - (half - radius)
    ox = max(qx, 0.0)
    oy = max(qy, 0.0)
    return math.hypot(ox, oy) + min(max(qx, qy), 0.0) - radius


def _segment_dist(px: float, py: float, ax: float, ay: float, bx: float, by: float) -> float:
    vx, vy = bx - ax, by - ay
    wx, wy = px - ax, py - ay
    denom = vx * vx + vy * vy
    t = _clamp01((wx * vx + wy * vy) / denom) if denom > 0.0 else 0.0
    return math.hypot(px - (ax + t * vx), py - (ay + t * vy))


def _poly_sdf(px: float, py: float, pts: list[tuple[float, float]]) -> float:
    """Signed distance to a simple closed polygon (negative inside)."""
    n = len(pts)
    d = float("inf")
    inside = False
    for i in range(n):
        ax, ay = pts[i]
        bx, by = pts[(i + 1) % n]
        sd = _segment_dist(px, py, ax, ay, bx, by)
        if sd < d:
            d = sd
        if (ay > py) != (by > py):
            x_int = ax + (py - ay) * (bx - ax) / (by - ay)
            if px < x_int:
                inside = not inside
    return -d if inside else d


def _blend(dst: list[float], r: float, g: float, b: float, a: float) -> None:
    if a <= 0.0:
        return
    inv = 1.0 - a
    out_a = a + dst[3] * inv
    if out_a <= 0.0:
        return
    dst[0] = (r * a + dst[0] * dst[3] * inv) / out_a
    dst[1] = (g * a + dst[1] * dst[3] * inv) / out_a
    dst[2] = (b * a + dst[2] * dst[3] * inv) / out_a
    dst[3] = out_a


def render_icon(size: int) -> bytes:
    """Render a crisp rounded-squircle badge with zipper track + cyan lightning pull."""
    rgba = bytearray(size * size * 4)
    aa = 1.5 / size

    # Lightning bolt polygon (normalized -1..1).
    bolt = [
        (0.08, -0.58),
        (-0.34, 0.06),
        (-0.02, 0.06),
        (-0.14, 0.58),
        (0.36, -0.10),
        (0.03, -0.10),
    ]

    for iy in range(size):
        py = ((iy + 0.5) / size) * 2.0 - 1.0
        for ix in range(size):
            px = ((ix + 0.5) / size) * 2.0 - 1.0
            col = [0.0, 0.0, 0.0, 0.0]

            # Outer soft drop-shadow rim inside transparent canvas margin.
            sd_card = _rounded_rect_sdf(px, py - 0.015, 0.88, 0.24)
            shadow_a = (1.0 - _smoothstep(-0.01, 0.09, sd_card)) * 0.32
            _blend(col, 0.02, 0.03, 0.08, shadow_a)

            # Main deep indigo-to-slate gradient rounded square.
            sd = _rounded_rect_sdf(px, py, 0.86, 0.23)
            card_a = 1.0 - _smoothstep(-aa, aa, sd)
            if card_a > 0.0:
                t = _clamp01((py + 0.86) / 1.72)
                s = _clamp01((px + 0.86) / 1.72)
                bg_r = 0.09 + 0.05 * (1.0 - t) + 0.03 * s
                bg_g = 0.11 + 0.08 * (1.0 - t) + 0.08 * s
                bg_b = 0.26 + 0.22 * (1.0 - t) + 0.10 * s
                _blend(col, bg_r, bg_g, bg_b, card_a)

                # Subtle diagonal cyan ambient glow behind the emblem.
                glow_d = math.hypot(px - 0.05, py + 0.08)
                glow_a = card_a * (1.0 - _smoothstep(0.0, 0.72, glow_d)) * 0.28
                _blend(col, 0.08, 0.82, 1.0, glow_a)

                # Zipper teeth running down the top & bottom center seam.
                for idx in (-5, -4, -3, 3, 4, 5):
                    ty = idx * 0.125
                    side = -0.075 if (idx & 1) == 0 else 0.075
                    tsd = _rounded_rect_sdf(px - side, py - ty, 0.068, 0.026)
                    # Stretch horizontally into short tooth pills.
                    qx = abs(px - side) - 0.085
                    qy = abs(py - ty) - 0.026
                    tooth_d = math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - 0.018
                    _ = tsd
                    if abs(ty) > 0.56 and abs(ty) < 0.78:
                        ta = card_a * (1.0 - _smoothstep(-aa, aa, tooth_d)) * 0.55
                        _blend(col, 0.65, 0.88, 1.0, ta)

                # Subtle crisp inner border highlight.
                rim_a = card_a * (1.0 - _smoothstep(0.0, 0.032, abs(sd + 0.022))) * 0.28
                _blend(col, 0.45, 0.88, 1.0, rim_a)

            # Cyan-to-sky lightning emblem in center.
            bd = _poly_sdf(px, py, bolt)
            bolt_glow = card_a * (1.0 - _smoothstep(0.0, 0.12, bd)) * 0.35
            _blend(col, 0.10, 0.90, 1.0, bolt_glow)
            ba = 1.0 - _smoothstep(-aa, aa, bd)
            if ba > 0.0:
                bt = _clamp01((py + 0.58) / 1.16)
                br = 0.24 + 0.10 * (1.0 - bt)
                bg = 0.96 - 0.24 * bt
                bb = 1.00 - 0.04 * bt
                _blend(col, br, bg, bb, ba)

            idx = (iy * size + ix) * 4
            rgba[idx] = min(255, int(col[0] * 255.0 + 0.5))
            rgba[idx + 1] = min(255, int(col[1] * 255.0 + 0.5))
            rgba[idx + 2] = min(255, int(col[2] * 255.0 + 0.5))
            rgba[idx + 3] = min(255, int(col[3] * 255.0 + 0.5))

    return _encode_png(size, size, rgba)


def write_ico(path: Path, png_by_size: list[tuple[int, bytes]]) -> None:
    count = len(png_by_size)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    entries = bytearray()
    blobs = bytearray()
    for sz, png in png_by_size:
        w = 0 if sz >= 256 else sz
        h = 0 if sz >= 256 else sz
        entries.extend(struct.pack("<BBBBHHII", w, h, 0, 0, 1, 32, len(png), offset))
        blobs.extend(png)
        offset += len(png)
    path.write_bytes(header + bytes(entries) + bytes(blobs))


def main() -> None:
    out_dir = Path(__file__).resolve().parent
    out_dir.mkdir(parents=True, exist_ok=True)
    ico_sizes = [16, 32, 48, 256]
    ico_pngs = [(sz, render_icon(sz)) for sz in ico_sizes]
    write_ico(out_dir / "unzippy.ico", ico_pngs)
    (out_dir / "unzippy_512.png").write_bytes(render_icon(512))
    (out_dir / "unzippy_1024.png").write_bytes(render_icon(1024))
    win11_assets = out_dir.parent / "windows" / "win11" / "Assets"
    win11_assets.mkdir(parents=True, exist_ok=True)
    (win11_assets / "Square44x44Logo.png").write_bytes(render_icon(44))
    (win11_assets / "StoreLogo.png").write_bytes(render_icon(50))
    (win11_assets / "Square150x150Logo.png").write_bytes(render_icon(150))
    print(f"Generated icons in {out_dir} and {win11_assets}")


if __name__ == "__main__":
    main()
