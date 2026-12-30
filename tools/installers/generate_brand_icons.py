#!/usr/bin/env python3
"""Generate DMRun World Stack SVGs, anti-aliased PNGs and optional Windows ICO.

The color SVG and rasterizer share one set of 1024-unit geometry. The activity
bar uses the separately spaced 24-unit monochrome master.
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

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
SIZE = 1024
TITLE = "DMRun · World Stack"

# Concentric rounded squares (inset, corner radius, fill), then filled planes.
RIM = (64, 208, "#3a3d42")
TILE = (80, 192, "#181818")
PLANES = (
    ("#585d66", ((192, 588), (512, 768), (832, 588), (832, 684), (512, 864), (192, 684))),
    ("#7e8490", ((192, 428), (512, 608), (832, 428), (832, 524), (512, 704), (192, 524))),
    ("#d4d9e1", ((192, 364), (320, 292), (512, 400), (704, 292), (832, 364), (512, 544))),
    ("#5c94ff", ((352, 246), (512, 156), (672, 246), (512, 336))),
)


def _rounded_rect_sdf(dx: float, dy: float, half: float, radius: float) -> float:
    """Exact signed distance to a centered rounded square, negative inside."""
    qx = abs(dx) - (half - radius)
    qy = abs(dy) - (half - radius)
    return math.hypot(max(qx, 0), max(qy, 0)) + min(max(qx, qy), 0) - radius


def _polygon_sdf(px: float, py: float, edges: list[tuple[int, int, int, int, int]]) -> float:
    """Nearest segment distance with an even-odd sign for concave notches."""
    inside = False
    nearest = math.inf
    for x, y, dx, dy, length2 in edges:
        vx, vy = px - x, py - y
        t = min(1.0, max(0.0, (vx * dx + vy * dy) / length2))
        ex, ey = vx - t * dx, vy - t * dy
        nearest = min(nearest, ex * ex + ey * ey)
        # A half-open crossing counts shared vertices once and skips horizontal edges.
        if (y > py) != (y + dy > py) and vx < vy * dx / dy:
            inside = not inside
    distance = math.sqrt(nearest)
    return -distance if inside else distance


def render_master_rgba(size: int = SIZE) -> bytearray:
    """Sample each SDF at pixel centers with a one-pixel coverage ramp."""
    out = bytearray(size * size * 4)
    scale = SIZE / size
    planes = []
    for fill, points in PLANES:
        edges = []
        for (x, y), (x1, y1) in zip(points, points[1:] + points[:1]):
            dx, dy = x1 - x, y1 - y
            edges.append((x, y, dx, dy, dx * dx + dy * dy))
        xs, ys = zip(*points)
        planes.append((min(xs), max(xs), min(ys), max(ys), edges, bytes.fromhex(fill[1:])))

    inset, radius, rim_fill = RIM
    rim = bytes.fromhex(rim_fill[1:])
    inner_inset, inner_radius, tile_fill = TILE
    tile = bytes.fromhex(tile_fill[1:])
    # Both corner arcs have the same center, so the inner SDF is a constant offset.
    rim_width = inner_inset - inset
    assert radius - inner_radius == rim_width
    center = SIZE / 2
    for y in range(size):
        py = (y + 0.5) * scale
        row = [
            (left, right, edges, fill)
            for left, right, top, bottom, edges, fill in planes
            if top - scale / 2 < py < bottom + scale / 2
        ]
        for x in range(size):
            px = (x + 0.5) * scale
            distance = _rounded_rect_sdf(px - center, py - center, center - inset, radius)
            if distance >= scale / 2:
                continue
            offset = (y * size + x) * 4
            out[offset + 3] = round(255 * min(1.0, 0.5 - distance / scale))
            inner = 0.5 - (distance + rim_width) / scale
            if inner < 1:
                color = rim if inner <= 0 else _blend(rim, tile, inner)
            else:
                color = tile
                # All planes are disjoint and lie entirely on the opaque tile.
                for left, right, edges, fill in row:
                    if left - scale / 2 < px < right + scale / 2:
                        coverage = 0.5 - _polygon_sdf(px, py, edges) / scale
                        if coverage > 0:
                            color = fill if coverage >= 1 else _blend(tile, fill, coverage)
                            break
            out[offset : offset + 3] = color
    return out


def _blend(background: bytes, foreground: bytes, coverage: float) -> bytes:
    return bytes(round(a + (b - a) * coverage) for a, b in zip(background, foreground))


def halve_rgba_premul(w: int, h: int, src: bytearray) -> tuple[int, int, bytearray]:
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


def build_svg_markup() -> str:
    lines = [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {SIZE} {SIZE}" '
        f'width="{SIZE}" height="{SIZE}" role="img" aria-label="{TITLE}">',
        f'  <title>{TITLE}</title>',
    ]
    for inset, radius, fill in (RIM, TILE):
        length = SIZE - 2 * inset
        lines.append(
            f'  <rect x="{inset}" y="{inset}" width="{length}" height="{length}" '
            f'rx="{radius}" fill="{fill}"/>'
        )
    paths: dict[str, list[str]] = {}
    for fill, points in PLANES:
        path = f"M{points[0][0]} {points[0][1]}"
        separator = " "
        for (x0, _), (x, y) in zip(points, points[1:]):
            if x == x0:
                path += f"V{y}"
                separator = "L"
            else:
                path += f"{separator}{x} {y}"
                separator = " "
        paths.setdefault(fill, []).append(path + "Z")
    for fill, shapes in paths.items():
        lines.append(f'  <path fill="{fill}" d="{" ".join(shapes)}"/>')
    return "\n".join([*lines, "</svg>", ""])


def build_activity_mono_svg() -> str:
    """The monochrome master keeps wider gaps at activity-bar sizes."""
    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24" fill="currentColor" role="img" aria-label="{TITLE}">
  <title>{TITLE}</title>
  <path d="M12 2.5 16.5 5 12 7.5 7.5 5Z
       M3 8.25 6.5 6.3 12 9.4 17.5 6.3 21 8.25 12 13.25Z
       M3 10.25 12 15.25 21 10.25V12.5L12 17.5 3 12.5Z
       M3 14.5 12 19.5 21 14.5V16.75L12 21.75 3 16.75Z"/>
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


def main(argv: list[str] | None = None) -> int:
    repo_root = Path(__file__).resolve().parents[2]
    parser = argparse.ArgumentParser(
        description="Generate deterministic DMRun World Stack brand icons."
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

    svg_bytes = build_svg_markup().encode("utf-8")
    activity_svg_bytes = build_activity_mono_svg().encode("utf-8")

    outputs = [
        (root / "client/src/brand/dmrun-icon.svg", svg_bytes, "SVG 1024x1024"),
        (root / "studio/assets/dmrun-studio-mark.svg", svg_bytes, "SVG 1024x1024"),
        (root / "tools/dmrun-agent-plugin/assets/logo.svg", svg_bytes, "SVG 1024x1024"),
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
        make_ico = repo_root / "tools/installers/windows/make_ico.py"
        dst_ico = root / "tools/installers/windows/dmrun-client.ico"
        res = subprocess.run(
            [
                sys.executable,
                # Keep the converter on its pure Python path even with Pillow installed.
                "-I",
                "-S",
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
