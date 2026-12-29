#!/usr/bin/env python3
"""Deterministic DMRun flat geometric D + Play brand icon generator.

Generates the canonical vector SVGs and anti-aliased raster PNG assets matching
DMRun's flat UI theme palette (#181818 / #343434 / #2b67d5 / #6fa0ff / #ffffff):
  - Dark flat rounded tile (#181818) with architectural hairline rim (#343434)
  - Bold optically centered geometric 'D' in DMRun signature cobalt (#2b67d5)
    with a crisp top-right quarter-arc highlight slice (#6fa0ff)
  - Pure-white Play/Run triangle (#ffffff) optically centered inside the 'D'
  - Matching 24x24 currentColor monochrome icon for VS Code Activity Bar

Uses a zero-dependency pure-Python analytical-SDF rasterizer so output is
bit-for-bit deterministic across Linux, Windows, macOS, and minimal CI/Nix hosts.

Outputs (relative to repo root by default):
  - client/src/brand/dmrun-icon.svg                 (vector master, 1024x1024)
  - studio/assets/dmrun-studio-mark.svg             (studio vector mark, 1024x1024)
  - native-client/assets/app-icon.png               (1024x1024 RGBA PNG)
  - client/brand/dmrun-mark.png                     (512x512 RGBA PNG)
  - client/brand/dmrun-icon.png                     (256x256 RGBA PNG)
  - client/dist/launcher-web/brand/dmrun-icon.png   (256x256 RGBA PNG)
  - tools/vscode-dmrun/media/dmrun-icon.png         (256x256 RGBA PNG)
  - tools/vscode-dmrun/media/dmrun-activity.svg     (24x24 monochrome SVG)
"""

from __future__ import annotations

import argparse
import hashlib
import math
import os
import struct
import subprocess
import sys
import time
import zlib
from pathlib import Path
from typing import List, Tuple

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

# ---------------------------------------------------------------------------
# Canonical DMRun Flat Theme Palette (exact CSS tokens from flat-theme.css)
# ---------------------------------------------------------------------------
BG_DARK = (0x18 / 255.0, 0x18 / 255.0, 0x18 / 255.0)        # #181818
RIM_GRAY = (0x34 / 255.0, 0x34 / 255.0, 0x34 / 255.0)       # #343434
COBALT = (0x2B / 255.0, 0x67 / 255.0, 0xD5 / 255.0)         # #2b67d5
COBALT_HI = (0x6F / 255.0, 0xA0 / 255.0, 0xFF / 255.0)      # #6fa0ff
WHITE = (1.0, 1.0, 1.0)                                      # #ffffff

# ---------------------------------------------------------------------------
# Canonical Geometry (in 1024x1024 master coordinates)
# ---------------------------------------------------------------------------
SIZE = 1024
CX = 512.0
CY = 512.0

TILE_INSET = 64.0
TILE_HALF = 512.0 - TILE_INSET  # 448.0 -> 896x896 tile
TILE_RADIUS = 208.0
RIM_WIDTH = 12.0

# Optically centered architectural 'D' (uniform 116px stroke)
D_LEFT = 222.0
D_TOP = 216.0
D_BOTTOM = 808.0
D_CORNER_R = 28.0
D_STROKE = 116.0
D_ARC_CX = 518.0
D_ARC_CY = 512.0
D_OUTER_R = 296.0
D_INNER_R = D_OUTER_R - D_STROKE  # 180.0
D_INNER_LEFT = D_LEFT + D_STROKE  # 338.0
D_INNER_TOP = D_TOP + D_STROKE    # 332.0
D_INNER_BOTTOM = D_BOTTOM - D_STROKE  # 692.0

# Pure-white Run/Play triangle optically centered inside the 'D' counter
TRI_A = (426.0, 374.0)
TRI_B = (646.0, 512.0)
TRI_C = (426.0, 650.0)


def _clamp01(v: float) -> float:
    if v <= 0.0:
        return 0.0
    if v >= 1.0:
        return 1.0
    return v


def _rounded_rect_sdf(dx: float, dy: float, hx: float, hy: float, r: float) -> float:
    """Exact Euclidean signed distance to an axis-aligned rounded rectangle."""
    qx = abs(dx) - (hx - r)
    qy = abs(dy) - (hy - r)
    ox = qx if qx > 0.0 else 0.0
    oy = qy if qy > 0.0 else 0.0
    outside = math.hypot(ox, oy)
    inside = qx if qx > qy else qy
    if inside > 0.0:
        inside = 0.0
    return outside + inside - r


def _rect_sdf(px: float, py: float, x0: float, y0: float, x1: float, y1: float) -> float:
    """Exact signed distance to an axis-aligned sharp rectangle."""
    cx = (x0 + x1) * 0.5
    cy = (y0 + y1) * 0.5
    hx = (x1 - x0) * 0.5
    hy = (y1 - y0) * 0.5
    dx = abs(px - cx) - hx
    dy = abs(py - cy) - hy
    ox = dx if dx > 0.0 else 0.0
    oy = dy if dy > 0.0 else 0.0
    inside = dx if dx > dy else dy
    if inside > 0.0:
        inside = 0.0
    return math.hypot(ox, oy) + inside


def _outer_d_sdf(px: float, py: float) -> float:
    """Exact signed distance to the outer 'D' silhouette."""
    if px >= D_ARC_CX:
        return math.hypot(px - D_ARC_CX, py - D_ARC_CY) - D_OUTER_R
    # Left half: rounded on left edge (x = D_LEFT), flat join at x = D_ARC_CX.
    # Extend the rounded rect right past D_ARC_CX by D_CORNER_R so only the left corners round.
    rx_mid = (D_LEFT + (D_ARC_CX + D_CORNER_R)) * 0.5
    rx_half = ((D_ARC_CX + D_CORNER_R) - D_LEFT) * 0.5
    ry_mid = D_ARC_CY
    ry_half = D_OUTER_R
    d_left = _rounded_rect_sdf(px - rx_mid, py - ry_mid, rx_half, ry_half, D_CORNER_R)
    d_circle = math.hypot(px - D_ARC_CX, py - D_ARC_CY) - D_OUTER_R
    return d_left if d_left < d_circle else d_circle


def _inner_d_sdf(px: float, py: float) -> float:
    """Exact signed distance to the inner 'D' counter hole."""
    if px >= D_ARC_CX:
        return math.hypot(px - D_ARC_CX, py - D_ARC_CY) - D_INNER_R
    d_rect = _rect_sdf(px, py, D_INNER_LEFT, D_INNER_TOP, D_ARC_CX + D_INNER_R, D_INNER_BOTTOM)
    d_circle = math.hypot(px - D_ARC_CX, py - D_ARC_CY) - D_INNER_R
    return d_rect if d_rect < d_circle else d_circle


def _d_ring_sdf(px: float, py: float) -> float:
    """Exact signed distance to the hollow 'D' shape (outer minus inner)."""
    d_out = _outer_d_sdf(px, py)
    d_in = _inner_d_sdf(px, py)
    neg_in = -d_in
    return d_out if d_out > neg_in else neg_in


def _prepare_triangle_edges(
    a: Tuple[float, float], b: Tuple[float, float], c: Tuple[float, float]
) -> Tuple[Tuple[float, float, float, float, float, float], ...]:
    """Precompute segment endpoints & outward unit normals for CCW/CW triangle SDF."""
    pts = (a, b, c)
    # Signed area * 2 (in y-down SVG coords, positive area => clockwise on screen)
    area2 = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    sign = 1.0 if area2 > 0.0 else -1.0
    edges = []
    for i in range(3):
        x0, y0 = pts[i]
        x1, y1 = pts[(i + 1) % 3]
        ex, ey = x1 - x0, y1 - y0
        elen = math.hypot(ex, ey)
        # Outward unit normal in y-down coords
        nx = (ey / elen) * sign
        ny = (-ex / elen) * sign
        edges.append((x0, y0, ex, ey, nx, ny))
    return tuple(edges)


_TRI_EDGES = _prepare_triangle_edges(TRI_A, TRI_B, TRI_C)


def _triangle_sdf(px: float, py: float) -> float:
    """Exact Euclidean signed distance to the Play triangle."""
    min_d2 = 1e18
    max_signed = -1e18
    for x0, y0, ex, ey, nx, ny in _TRI_EDGES:
        vx, vy = px - x0, py - y0
        s = vx * nx + vy * ny
        if s > max_signed:
            max_signed = s
        e2 = ex * ex + ey * ey
        t = (vx * ex + vy * ey) / e2
        if t < 0.0:
            t = 0.0
        elif t > 1.0:
            t = 1.0
        dx = vx - ex * t
        dy = vy - ey * t
        d2 = dx * dx + dy * dy
        if d2 < min_d2:
            min_d2 = d2
    dist = math.sqrt(min_d2)
    return dist if max_signed > 0.0 else -dist


def render_master_rgba(size: int = SIZE) -> bytearray:
    """Render the canonical flat D + Play DMRun app icon at `size x size` RGBA."""
    out = bytearray(size * size * 4)
    scale = SIZE / float(size)
    inv_scale = float(size) / SIZE  # pixels per master unit

    bg_r, bg_g, bg_b = BG_DARK
    rim_r, rim_g, rim_b = RIM_GRAY
    cb_r, cb_g, cb_b = COBALT
    hi_r, hi_g, hi_b = COBALT_HI

    d_xmin = D_LEFT - 4.0
    d_xmax = D_ARC_CX + D_OUTER_R + 4.0
    d_ymin = D_TOP - 4.0
    d_ymax = D_BOTTOM + 4.0

    tri_xmin = TRI_A[0] - 4.0
    tri_xmax = TRI_B[0] + 4.0
    tri_ymin = TRI_A[1] - 4.0
    tri_ymax = TRI_C[1] + 4.0

    tile_flat_half = TILE_HALF - TILE_RADIUS - RIM_WIDTH - 4.0

    for y in range(size):
        py = (y + 0.5) * scale
        dy = py - CY
        ady = abs(dy)
        in_d_y = d_ymin <= py <= d_ymax
        in_tri_y = tri_ymin <= py <= tri_ymax
        row_off = y * size * 4

        for x in range(size):
            px = (x + 0.5) * scale
            dx = px - CX
            adx = abs(dx)

            # 1. Outer rounded tile + subtle #343434 architectural rim
            if adx <= tile_flat_half and ady <= tile_flat_half:
                tile_cov = 1.0
                r, g, b = bg_r, bg_g, bg_b
            else:
                sd_tile = _rounded_rect_sdf(dx, dy, TILE_HALF, TILE_HALF, TILE_RADIUS)
                sd_px = sd_tile * inv_scale
                if sd_px >= 0.5:
                    continue
                tile_cov = 1.0 if sd_px <= -0.5 else _clamp01(0.5 - sd_px)
                # Rim covers sd_tile in [-RIM_WIDTH, 0]
                rim_inner_px = (sd_tile + RIM_WIDTH) * inv_scale
                if rim_inner_px <= -0.5:
                    r, g, b = bg_r, bg_g, bg_b
                else:
                    rim_t = 1.0 if rim_inner_px >= 0.5 else _clamp01(0.5 + rim_inner_px)
                    r = bg_r + (rim_r - bg_r) * rim_t
                    g = bg_g + (rim_g - bg_g) * rim_t
                    b = bg_b + (rim_b - bg_b) * rim_t

            # 2. Geometric 'D' frame (#2b67d5 with #6fa0ff top-right quarter-arc)
            if in_d_y and d_xmin <= px <= d_xmax:
                sd_d = _d_ring_sdf(px, py) * inv_scale
                if sd_d < 0.5:
                    d_cov = 1.0 if sd_d <= -0.5 else _clamp01(0.5 - sd_d)
                    # Crisp anti-aliased quarter-arc split at x = D_ARC_CX, y = D_ARC_CY
                    hi_x = _clamp01(0.5 + (px - D_ARC_CX) * inv_scale)
                    hi_y = _clamp01(0.5 + (D_ARC_CY - py) * inv_scale)
                    hi_t = hi_x * hi_y
                    dr = cb_r + (hi_r - cb_r) * hi_t
                    dg = cb_g + (hi_g - cb_g) * hi_t
                    db = cb_b + (hi_b - cb_b) * hi_t
                    inv_d = 1.0 - d_cov
                    r = dr * d_cov + r * inv_d
                    g = dg * d_cov + g * inv_d
                    b = db * d_cov + b * inv_d

            # 3. Pure-white Play/Run triangle
            if in_tri_y and tri_xmin <= px <= tri_xmax:
                sd_tri = _triangle_sdf(px, py) * inv_scale
                if sd_tri < 0.5:
                    t_cov = 1.0 if sd_tri <= -0.5 else _clamp01(0.5 - sd_tri)
                    inv_t = 1.0 - t_cov
                    r = t_cov + r * inv_t
                    g = t_cov + g * inv_t
                    b = t_cov + b * inv_t

            off = row_off + x * 4
            out[off] = 255 if r >= 1.0 else (0 if r <= 0.0 else int(r * 255.0 + 0.5))
            out[off + 1] = 255 if g >= 1.0 else (0 if g <= 0.0 else int(g * 255.0 + 0.5))
            out[off + 2] = 255 if b >= 1.0 else (0 if b <= 0.0 else int(b * 255.0 + 0.5))
            out[off + 3] = int(tile_cov * 255.0 + 0.5)

    return out


def halve_rgba_premul(w: int, h: int, src: bytearray) -> Tuple[int, int, bytearray]:
    """Exact 2x2 premultiplied-alpha box downscale for supersampled smaller mip sizes."""
    nw, nh = w // 2, h // 2
    dst = bytearray(nw * nh * 4)
    row_stride = w * 4
    for y in range(nh):
        sy0 = (y * 2) * row_stride
        sy1 = sy0 + row_stride
        dy = y * nw * 4
        for x in range(nw):
            i00 = sy0 + x * 8
            i10 = i00 + 4
            i01 = sy1 + x * 8
            i11 = i01 + 4

            a00 = src[i00 + 3]
            a10 = src[i10 + 3]
            a01 = src[i01 + 3]
            a11 = src[i11 + 3]
            a_sum = a00 + a10 + a01 + a11
            if a_sum == 0:
                continue
            doff = dy + x * 4
            half_a = a_sum >> 1
            r_sum = src[i00] * a00 + src[i10] * a10 + src[i01] * a01 + src[i11] * a11
            g_sum = (
                src[i00 + 1] * a00
                + src[i10 + 1] * a10
                + src[i01 + 1] * a01
                + src[i11 + 1] * a11
            )
            b_sum = (
                src[i00 + 2] * a00
                + src[i10 + 2] * a10
                + src[i01 + 2] * a01
                + src[i11 + 2] * a11
            )
            dst[doff] = (r_sum + half_a) // a_sum
            dst[doff + 1] = (g_sum + half_a) // a_sum
            dst[doff + 2] = (b_sum + half_a) // a_sum
            dst[doff + 3] = (a_sum + 2) >> 2
    return nw, nh, dst


def encode_png_rgba(width: int, height: int, rgba: bytes | bytearray) -> bytes:
    """Encode an 8-bit RGBA buffer into a compact, standard non-interlaced PNG."""

    def chunk(tag: bytes, payload: bytes) -> bytes:
        crc = zlib.crc32(tag)
        crc = zlib.crc32(payload, crc) & 0xFFFFFFFF
        return struct.pack(">I4s", len(payload), tag) + payload + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    stride = width * 4
    raw = bytearray(height * (1 + stride))
    mv = memoryview(rgba)
    for y in range(height):
        src_off = y * stride
        dst_off = y * (1 + stride)
        # Filter type 1 (Sub) compresses flat solid interiors tightly
        raw[dst_off] = 1
        row = mv[src_off : src_off + stride]
        out_base = dst_off + 1
        raw[out_base : out_base + 4] = row[0:4]
        for i in range(4, stride):
            raw[out_base + i] = (row[i] - row[i - 4]) & 0xFF
    compressed = zlib.compress(bytes(raw), level=9)
    return (
        PNG_SIGNATURE
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", compressed)
        + chunk(b"IEND", b"")
    )


def build_svg_markup(title: str = "DMRun") -> str:
    """Build the canonical flat geometric D + Play vector SVG logo."""
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024" role="img" aria-label="{title}">
  <title>{title}</title>
  <rect x="64" y="64" width="896" height="896" rx="208" fill="#181818"/>
  <rect x="70" y="70" width="884" height="884" rx="202" fill="none" stroke="#343434" stroke-width="12"/>
  <path fill="#2b67d5" fill-rule="evenodd" d="M 250 216 H 518 A 296 296 0 0 1 518 808 H 250 A 28 28 0 0 1 222 780 V 244 A 28 28 0 0 1 250 216 Z M 338 332 V 692 H 518 A 180 180 0 0 0 518 332 Z"/>
  <path fill="#6fa0ff" d="M 518 216 A 296 296 0 0 1 814 512 H 698 A 180 180 0 0 0 518 332 Z"/>
  <path fill="#ffffff" d="M 426 374 L 646 512 L 426 650 Z"/>
</svg>
"""


def build_activity_mono_svg() -> str:
    """Build the matching 24x24 currentColor monochrome icon for VS Code Activity Bar."""
    return """<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">
  <path fill="currentColor" fill-rule="evenodd" d="M 3 3 H 11.5 A 9 9 0 0 1 11.5 21 H 3 Z M 6 6 V 18 H 11.5 A 6 6 0 0 0 11.5 6 Z M 8.8 8.3 L 15.2 12 L 8.8 15.7 Z"/>
</svg>
"""


def _write_atomic(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + f".tmp.{os.getpid()}")
    try:
        tmp.write_bytes(data)
        tmp.replace(path)
    finally:
        if tmp.exists():
            tmp.unlink()


def main(argv: List[str] | None = None) -> int:
    repo_root = Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser(
        description="Generate deterministic flat geometric D + Play DMRun brand icons."
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=repo_root,
        help="Repository root directory (default: auto-detected)",
    )
    parser.add_argument(
        "--web-icon-size",
        type=int,
        choices=(128, 256),
        default=256,
        help="Resolution for launcher-web/brand/dmrun-icon.png (default: 256)",
    )
    parser.add_argument(
        "--with-ico",
        action="store_true",
        help="Also invoke tools/installers/windows/make_ico.py to refresh dmrun-client.ico",
    )
    args = parser.parse_args(argv)
    root: Path = args.repo_root.resolve()

    t0 = time.monotonic()
    rgba_1024 = render_master_rgba(SIZE)
    png_1024 = encode_png_rgba(SIZE, SIZE, rgba_1024)

    w512, h512, rgba_512 = halve_rgba_premul(SIZE, SIZE, rgba_1024)
    png_512 = encode_png_rgba(w512, h512, rgba_512)

    w256, h256, rgba_256 = halve_rgba_premul(w512, h512, rgba_512)
    png_256 = encode_png_rgba(w256, h256, rgba_256)
    if args.web_icon_size == 128:
        w_web, h_web, rgba_web = halve_rgba_premul(w256, h256, rgba_256)
        png_web = encode_png_rgba(w_web, h_web, rgba_web)
    else:
        w_web, h_web = w256, h256
        png_web = png_256

    svg_bytes = build_svg_markup("DMRun").encode("utf-8")
    studio_svg_bytes = build_svg_markup("DMRun Studio").encode("utf-8")
    activity_svg_bytes = build_activity_mono_svg().encode("utf-8")

    outputs = [
        (root / "client/src/brand/dmrun-icon.svg", svg_bytes, "SVG 1024x1024"),
        (root / "studio/assets/dmrun-studio-mark.svg", studio_svg_bytes, "SVG 1024x1024"),
        (root / "native-client/assets/app-icon.png", png_1024, "PNG 1024x1024"),
        (root / "client/brand/dmrun-mark.png", png_512, f"PNG {w512}x{h512}"),
        (root / "client/brand/dmrun-icon.png", png_web, f"PNG {w_web}x{h_web}"),
        (
            root / "client/dist/launcher-web/brand/dmrun-icon.png",
            png_web,
            f"PNG {w_web}x{h_web}",
        ),
        (
            root / "tools/vscode-dmrun/media/dmrun-icon.png",
            png_256,
            f"PNG {w256}x{h256}",
        ),
        (
            root / "tools/vscode-dmrun/media/dmrun-activity.svg",
            activity_svg_bytes,
            "SVG 24x24 mono",
        ),
    ]

    for dst, blob, desc in outputs:
        _write_atomic(dst, blob)
        digest = hashlib.sha256(blob).hexdigest()[:12]
        rel = dst.relative_to(root)
        print(f"[brand-icons] wrote {rel} ({desc}, {len(blob)} bytes, sha256={digest})")

    if args.with_ico:
        make_ico = root / "tools/installers/windows/make_ico.py"
        dst_ico = root / "tools/installers/windows/dmrun-client.ico"
        res = subprocess.run(
            [
                sys.executable,
                str(make_ico),
                str(root / "native-client/assets/app-icon.png"),
                str(dst_ico),
            ],
            check=False,
        )
        if res.returncode != 0:
            return res.returncode

    elapsed = time.monotonic() - t0
    print(f"[brand-icons] done in {elapsed:.2f}s (zero external deps, deterministic)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
