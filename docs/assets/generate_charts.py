#!/usr/bin/env python3
"""Generate light and dark GitHub-ready SVG benchmark charts for unzippy.

Pure Python standard library — zero external dependencies.
Output files are written alongside this script in docs/assets/.
"""

from __future__ import annotations

import html
from pathlib import Path
import xml.etree.ElementTree as ET

OUT_DIR = Path(__file__).resolve().parent

FONT_SANS = (
    "-apple-system, BlinkMacSystemFont, 'Segoe UI', Helvetica, Arial, sans-serif"
)
FONT_MONO = (
    "ui-monospace, SFMono-Regular, 'SF Mono', Menlo, Consolas, monospace"
)

THEMES = {
    "dark": {
        "bg": "#0d1117",
        "border": "#30363d",
        "card_alt": "#161b22",
        "title": "#f0f6fc",
        "text": "#e6edf3",
        "muted": "#8b949e",
        "subtle": "#6e7681",
        "grid": "#21262d",
        "axis": "#30363d",
        "unzippy_start": "#22d3ee",
        "unzippy_end": "#3b82f6",
        "unzippy_alt_start": "#06b6d4",
        "unzippy_alt_end": "#6366f1",
        "ripunzip": "#f59e0b",
        "bsdtar": "#a78bfa",
        "7zip": "#60a5fa",
        "infozip": "#6e7681",
        "ditto": "#f97316",
        "single": "#6e7681",
        "pill_bg": "#0c2d3b",
        "pill_border": "#0891b2",
        "pill_text": "#67e8f9",
        "pill_muted_bg": "#21262d",
        "pill_muted_border": "#30363d",
        "pill_muted_text": "#8b949e",
    },
    "light": {
        "bg": "#ffffff",
        "border": "#d0d7de",
        "card_alt": "#f6f8fa",
        "title": "#1f2328",
        "text": "#1f2328",
        "muted": "#57606a",
        "subtle": "#6e7781",
        "grid": "#eaeef2",
        "axis": "#d0d7de",
        "unzippy_start": "#0284c7",
        "unzippy_end": "#2563eb",
        "unzippy_alt_start": "#0891b2",
        "unzippy_alt_end": "#4f46e5",
        "ripunzip": "#d97706",
        "bsdtar": "#7c3aed",
        "7zip": "#64748b",
        "infozip": "#94a3b8",
        "ditto": "#ea580c",
        "single": "#94a3b8",
        "pill_bg": "#e0f2fe",
        "pill_border": "#7dd3fc",
        "pill_text": "#0369a1",
        "pill_muted_bg": "#f6f8fa",
        "pill_muted_border": "#d0d7de",
        "pill_muted_text": "#57606a",
    },
}

TOOLS = [
    ("unzippy", "unzippy"),
    ("ripunzip", "ripunzip 2.0.3"),
    ("bsdtar", "bsdtar 3.8.9"),
    ("7zip", "7-Zip 26.05"),
    ("infozip", "Info-ZIP 6.00"),
]

# Verified Windows 11 shootout medians (Ryzen 7 9800X3D, NVMe, warm cache, 100% SHA-256 verified)
WINDOWS_DATA = [
    {
        "name": "stored-large",
        "desc": "32×32 MiB Stored, 1 GiB",
        "times": {
            "unzippy": 0.103,
            "bsdtar": 0.447,
            "7zip": 0.628,
            "ripunzip": 0.916,
            "infozip": 2.916,
        },
        "speedup": "4.3× faster",
    },
    {
        "name": "single-huge-real",
        "desc": "1×1 GiB Deflate, 3.3×",
        "times": {
            "unzippy": 0.415,
            "bsdtar": 0.931,
            "ripunzip": 1.535,
            "7zip": 1.863,
            "infozip": 3.008,
        },
        "speedup": "2.2× faster",
    },
    {
        "name": "small-flat",
        "desc": "20k files, 78 MiB, 1 dir",
        "times": {
            "unzippy": 1.028,
            "bsdtar": 1.789,
            "7zip": 1.903,
            "ripunzip": 2.416,
            "infozip": 4.417,
        },
        "speedup": "1.7× faster",
    },
    {
        "name": "single-huge",
        "desc": "1×2 GiB Deflate",
        "times": {
            "unzippy": 0.541,
            "bsdtar": 0.833,
            "ripunzip": 1.470,
            "7zip": 1.842,
            "infozip": 4.345,
        },
        "speedup": "1.5× faster",
    },
    {
        "name": "small-nested",
        "desc": "40k files, 256 dirs",
        "times": {
            "unzippy": 1.011,
            "ripunzip": 1.414,
            "bsdtar": 3.943,
            "7zip": 4.856,
            "infozip": 10.526,
        },
        "speedup": "1.4× faster",
    },
    {
        "name": "zstd-multi",
        "desc": "32×32 MiB Zstd, 1 GiB",
        "times": {
            "unzippy": 0.079,
            "ripunzip": 0.100,
            "bsdtar": "failed",
            "7zip": 0.678,
            "infozip": "N/A",
        },
        "speedup": "1.3× faster",
    },
    {
        "name": "many-dirs",
        "desc": "30k files, 5k dirs",
        "times": {
            "unzippy": 1.161,
            "ripunzip": 1.425,
            "7zip": 3.079,
            "bsdtar": 3.183,
            "infozip": 9.526,
        },
        "speedup": "1.2× faster",
    },
]

# Verified Apple M2 (8-core) real-world 5.32 GiB GeoTIFF (sksTradhojd04.zip)
MACOS_DATA = [
    {
        "name": "unzippy -t --seek-index",
        "desc": "Verify only • cached index",
        "seconds": 2.08,
        "rate": "2,623 MiB/s",
        "badge": "6.9× vs Finder",
        "kind": "unzippy_alt",
    },
    {
        "name": "unzippy --seek-index",
        "desc": "Extract • cached index",
        "seconds": 3.35,
        "rate": "1,627 MiB/s",
        "badge": "4.3× faster",
        "kind": "unzippy",
    },
    {
        "name": "unzippy",
        "desc": "Extract • default (8 threads)",
        "seconds": 3.46,
        "rate": "1,575 MiB/s",
        "badge": "4.2× faster",
        "kind": "unzippy",
    },
    {
        "name": "macOS ditto",
        "desc": "Built-in Finder engine",
        "seconds": 14.40,
        "rate": "378 MiB/s",
        "badge": "1.0× baseline",
        "kind": "ditto",
    },
    {
        "name": "Single-core baseline",
        "desc": "unzippy -j 1 -t",
        "seconds": 17.13,
        "rate": "318 MiB/s",
        "badge": "0.84×",
        "kind": "single",
    },
]


def esc(text: str) -> str:
    return html.escape(text, quote=True)


def fmt_sec(val: float) -> str:
    return f"{val:.3f}s"


def render_windows_svg(theme_name: str) -> str:
    c = THEMES[theme_name]
    w, h = 900, 742
    plot_x = 216
    plot_w = 466
    pill_x = 768
    pill_w = 104
    top_y = 126
    group_step = 82
    bar_h = 10
    bar_gap = 3

    parts: list[str] = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img" aria-label="Windows 11 Extraction Time vs. Competitors">',
        "<defs>",
        f'  <linearGradient id="win-uz-{theme_name}" x1="0%" y1="0%" x2="100%" y2="0%">',
        f'    <stop offset="0%" stop-color="{c["unzippy_start"]}"/>',
        f'    <stop offset="100%" stop-color="{c["unzippy_end"]}"/>',
        "  </linearGradient>",
        "</defs>",
        f'<rect x="0.5" y="0.5" width="{w - 1}" height="{h - 1}" rx="12" fill="{c["bg"]}" stroke="{c["border"]}"/>',
        # Header
        f'<text x="28" y="38" fill="{c["title"]}" font-family="{FONT_SANS}" font-size="19" font-weight="700">Windows 11 — Extraction Time vs. Competitors</text>',
        f'<text x="28" y="60" fill="{c["muted"]}" font-family="{FONT_SANS}" font-size="12.5">Wall-clock time per workload, scaled per row to slowest tool (shorter is faster)  •  Ryzen 7 9800X3D, NVMe, warm cache  •  100% SHA-256 verified</text>',
    ]

    # Legend
    lx = 28
    ly = 84
    legend_offsets = [0, 98, 224, 338, 444]
    for (key, label), dx in zip(TOOLS, legend_offsets):
        tx = lx + dx
        fill = f"url(#win-uz-{theme_name})" if key == "unzippy" else c[key]
        parts.append(
            f'<rect x="{tx}" y="{ly}" width="12" height="12" rx="3" fill="{fill}"/>'
        )
        weight = "700" if key == "unzippy" else "500"
        tfill = c["title"] if key == "unzippy" else c["muted"]
        parts.append(
            f'<text x="{tx + 18}" y="{ly + 10}" fill="{tfill}" font-family="{FONT_SANS}" font-size="11.5" font-weight="{weight}">{esc(label)}</text>'
        )

    parts.append(
        f'<text x="{pill_x + pill_w / 2:.1f}" y="{ly + 10}" text-anchor="middle" fill="{c["subtle"]}" font-family="{FONT_SANS}" font-size="11" font-weight="600">vs. fastest rival</text>'
    )

    # Vertical gridlines
    grid_bottom = top_y + len(WINDOWS_DATA) * group_step - 16
    for pct in (0, 25, 50, 75, 100):
        gx = plot_x + (pct / 100.0) * plot_w
        stroke = c["axis"] if pct == 0 else c["grid"]
        dash = "" if pct in (0, 100) else ' stroke-dasharray="3 4"'
        parts.append(
            f'<line x1="{gx:.1f}" y1="{top_y - 10}" x2="{gx:.1f}" y2="{grid_bottom}" stroke="{stroke}" stroke-width="1"{dash}/>'
        )
        grid_label = "100% (slowest)" if pct == 100 else f"{pct}%"
        parts.append(
            f'<text x="{gx:.1f}" y="{top_y - 16}" text-anchor="middle" fill="{c["subtle"]}" font-family="{FONT_MONO}" font-size="10">{grid_label}</text>'
        )

    # Groups
    for gi, item in enumerate(WINDOWS_DATA):
        gy = top_y + gi * group_step
        if gi % 2 == 1:
            parts.append(
                f'<rect x="16" y="{gy - 7}" width="{w - 32}" height="{group_step - 4}" rx="8" fill="{c["card_alt"]}" opacity="0.55"/>'
            )

        # Left label
        mid_y = gy + 31
        parts.append(
            f'<text x="{plot_x - 16}" y="{mid_y - 2}" text-anchor="end" fill="{c["title"]}" font-family="{FONT_MONO}" font-size="12.5" font-weight="600">{esc(item["name"])}</text>'
        )
        parts.append(
            f'<text x="{plot_x - 16}" y="{mid_y + 15}" text-anchor="end" fill="{c["muted"]}" font-family="{FONT_SANS}" font-size="10.5">{esc(item["desc"])}</text>'
        )

        max_time = max(
            float(v) for v in item["times"].values() if isinstance(v, (int, float))
        )
        for ti, (key, _label) in enumerate(TOOLS):
            by = gy + ti * (bar_h + bar_gap)
            val = item["times"][key]
            if isinstance(val, str):
                parts.append(
                    f'<text x="{plot_x + 8}" y="{by + 8.5}" fill="{c["subtle"]}" font-family="{FONT_SANS}" font-size="10" font-style="italic">{esc(val)}</text>'
                )
                continue

            ratio = val / max_time
            bw = max(12.0, ratio * plot_w)
            fill = f"url(#win-uz-{theme_name})" if key == "unzippy" else c[key]
            parts.append(
                f'<rect x="{plot_x}" y="{by}" width="{bw:.1f}" height="{bar_h}" rx="3" fill="{fill}"/>'
            )
            label_x = plot_x + bw + 7
            label_fill = c["pill_text"] if key == "unzippy" else c["muted"]
            label_weight = "700" if key == "unzippy" else "500"
            parts.append(
                f'<text x="{label_x:.1f}" y="{by + 8.5}" fill="{label_fill}" font-family="{FONT_MONO}" font-size="10" font-weight="{label_weight}">{fmt_sec(val)}</text>'
            )

        # Speedup pill
        py = gy + 19
        parts.append(
            f'<rect x="{pill_x}" y="{py}" width="{pill_w}" height="24" rx="12" fill="{c["pill_bg"]}" stroke="{c["pill_border"]}" stroke-width="1"/>'
        )
        parts.append(
            f'<text x="{pill_x + pill_w / 2:.1f}" y="{py + 16}" text-anchor="middle" fill="{c["pill_text"]}" font-family="{FONT_SANS}" font-size="11.5" font-weight="700">{esc(item["speedup"])}</text>'
        )

    # Footer
    parts.append(
        f'<text x="28" y="{h - 20}" fill="{c["subtle"]}" font-family="{FONT_SANS}" font-size="11">#1 across all 11/11 benchmark corpora (1.17×–28× faster). Shown: 7 representative shapes. Full tables &amp; raw JSONs in docs/benchmarks.md.</text>'
    )
    parts.append("</svg>")
    return "\n".join(parts) + "\n"


def render_macos_svg(theme_name: str) -> str:
    c = THEMES[theme_name]
    w, h = 900, 392
    plot_x = 248
    plot_w = 432
    max_s = 18.0
    top_y = 104
    row_step = 48
    bar_h = 26

    parts: list[str] = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img" aria-label="macOS Apple M2 Real-World 5.32 GiB Archive Benchmark">',
        "<defs>",
        f'  <linearGradient id="mac-uz-{theme_name}" x1="0%" y1="0%" x2="100%" y2="0%">',
        f'    <stop offset="0%" stop-color="{c["unzippy_start"]}"/>',
        f'    <stop offset="100%" stop-color="{c["unzippy_end"]}"/>',
        "  </linearGradient>",
        f'  <linearGradient id="mac-uz-alt-{theme_name}" x1="0%" y1="0%" x2="100%" y2="0%">',
        f'    <stop offset="0%" stop-color="{c["unzippy_alt_start"]}"/>',
        f'    <stop offset="100%" stop-color="{c["unzippy_alt_end"]}"/>',
        "  </linearGradient>",
        "</defs>",
        f'<rect x="0.5" y="0.5" width="{w - 1}" height="{h - 1}" rx="12" fill="{c["bg"]}" stroke="{c["border"]}"/>',
        f'<text x="28" y="38" fill="{c["title"]}" font-family="{FONT_SANS}" font-size="19" font-weight="700">macOS Apple M2 — Real-World 5.32 GiB Archive</text>',
        f'<text x="28" y="60" fill="{c["muted"]}" font-family="{FONT_SANS}" font-size="12.5">Single 5.32 GiB GeoTIFF (Deflate, 2% compression)  •  Wall-clock time (shorter is faster)  •  Apple M2 (8 cores)</text>',
    ]

    grid_bottom = top_y + len(MACOS_DATA) * row_step - 12
    for s in (0, 3, 6, 9, 12, 15, 18):
        gx = plot_x + (s / max_s) * plot_w
        stroke = c["axis"] if s == 0 else c["grid"]
        dash = "" if s == 0 else ' stroke-dasharray="3 4"'
        parts.append(
            f'<line x1="{gx:.1f}" y1="{top_y - 8}" x2="{gx:.1f}" y2="{grid_bottom}" stroke="{stroke}" stroke-width="1"{dash}/>'
        )
        parts.append(
            f'<text x="{gx:.1f}" y="{top_y - 14}" text-anchor="middle" fill="{c["subtle"]}" font-family="{FONT_MONO}" font-size="10">{s}s</text>'
        )

    for i, item in enumerate(MACOS_DATA):
        ry = top_y + i * row_step
        if i % 2 == 1:
            parts.append(
                f'<rect x="16" y="{ry - 6}" width="{w - 32}" height="{row_step - 4}" rx="8" fill="{c["card_alt"]}" opacity="0.55"/>'
            )

        is_uz = item["kind"] in ("unzippy", "unzippy_alt")
        name_weight = "700" if is_uz else "600"
        name_fill = c["title"] if is_uz else c["text"]
        parts.append(
            f'<text x="{plot_x - 16}" y="{ry + 12}" text-anchor="end" fill="{name_fill}" font-family="{FONT_MONO if is_uz else FONT_SANS}" font-size="12" font-weight="{name_weight}">{esc(item["name"])}</text>'
        )
        parts.append(
            f'<text x="{plot_x - 16}" y="{ry + 28}" text-anchor="end" fill="{c["muted"]}" font-family="{FONT_SANS}" font-size="10.5">{esc(item["desc"])}</text>'
        )

        bw = max(6.0, (item["seconds"] / max_s) * plot_w)
        if item["kind"] == "unzippy":
            fill = f"url(#mac-uz-{theme_name})"
        elif item["kind"] == "unzippy_alt":
            fill = f"url(#mac-uz-alt-{theme_name})"
        else:
            fill = c[item["kind"]]

        parts.append(
            f'<rect x="{plot_x}" y="{ry + 5}" width="{bw:.1f}" height="{bar_h}" rx="5" fill="{fill}"/>'
        )

        # Wall time + throughput in dedicated right-hand column
        stat_x = plot_x + plot_w + 16
        parts.append(
            f'<text x="{stat_x}" y="{ry + 15}" fill="{name_fill}" font-family="{FONT_MONO}" font-size="12" font-weight="{name_weight}">{item["seconds"]:.2f}s</text>'
        )
        parts.append(
            f'<text x="{stat_x}" y="{ry + 30}" fill="{c["muted"]}" font-family="{FONT_MONO}" font-size="10">{esc(item["rate"])}</text>'
        )

        # Speedup badge
        pill_x = 772
        pill_w = 104
        py = ry + 6
        if is_uz:
            pbg, pbd, ptx = c["pill_bg"], c["pill_border"], c["pill_text"]
        else:
            pbg, pbd, ptx = c["pill_muted_bg"], c["pill_muted_border"], c["pill_muted_text"]
        parts.append(
            f'<rect x="{pill_x}" y="{py}" width="{pill_w}" height="24" rx="12" fill="{pbg}" stroke="{pbd}" stroke-width="1"/>'
        )
        parts.append(
            f'<text x="{pill_x + pill_w / 2:.1f}" y="{py + 16}" text-anchor="middle" fill="{ptx}" font-family="{FONT_SANS}" font-size="11" font-weight="700">{esc(item["badge"])}</text>'
        )

    parts.append(
        f'<text x="28" y="{h - 18}" fill="{c["subtle"]}" font-family="{FONT_SANS}" font-size="11">unzippy v0.4.0 vs. macOS built-in ditto (Finder engine). Verify uses --seek-index (43 MiB sidecar).</text>'
    )
    parts.append("</svg>")
    return "\n".join(parts) + "\n"


def main() -> None:
    outputs = {
        "bench-windows-competitors-dark.svg": render_windows_svg("dark"),
        "bench-windows-competitors-light.svg": render_windows_svg("light"),
        "bench-macos-realworld-dark.svg": render_macos_svg("dark"),
        "bench-macos-realworld-light.svg": render_macos_svg("light"),
    }
    for filename, svg in outputs.items():
        path = OUT_DIR / filename
        path.write_text(svg, encoding="utf-8")
        # Validate well-formed XML
        ET.parse(path)
        print(f"wrote {path.name} ({path.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
