#!/usr/bin/env python3
"""Draw the original Postroom app icon from a 32-cell grid and encode it as PNG."""

import argparse
import math
from pathlib import Path
import struct
import zlib


SIZE = 1024
GRID = 32
PIXEL = SIZE // GRID


def rgb(value: str) -> tuple[int, int, int]:
    red, green, blue = bytes.fromhex(value)
    return red, green, blue


def postal_art() -> list[list[tuple[int, int, int] | None]]:
    """Paint a letter, folded envelope and seal on a fixed integer grid."""
    cells = [[None] * GRID for _ in range(GRID)]
    ink = rgb("102b26")
    crease = rgb("23594a")
    edge = rgb("4d9078")
    mint = rgb("96dbb6")
    mint_light = rgb("b7eccd")
    mint_shade = rgb("76bd9c")
    ivory = rgb("fff1d4")
    paper_shade = rgb("e7d2ad")
    peach = rgb("ffc39a")
    coral = rgb("d47d5b")
    pocket_shadow = rgb("0d251f")

    def span(y: int, start: int, end: int, color: tuple[int, int, int]) -> None:
        cells[y][start:end] = [color] * (end - start)

    # Embossed pocket outline. The shadow shares the same pixel pitch.
    for y in range(14, 26):
        span(y + 1, 6, 27, pocket_shadow)
    for y in range(14, 25):
        span(y, 5, 27, ink)
    span(13, 6, 26, ink)
    span(25, 6, 26, ink)

    # A square sheet with a clipped top corner sits behind the folds.
    span(6, 10, 22, ink)
    for y in range(7, 17):
        span(y, 8, 24, ink)
        span(y, 9 if y > 8 else 10, 22 if y == 7 else 23, ivory)
    span(8, 21, 23, paper_shade)
    span(10, 11, 17, edge)
    span(12, 11, 15, paper_shade)
    for y in range(10, 13):
        span(y, 18, 21, peach)
    span(12, 18, 21, coral)

    # Unequal mint planes keep both diagonals readable in a thumbnail.
    for y in range(14, 25):
        span(y, 6, 26, mint)
    for y, fold in enumerate((7, 8, 9, 11, 12, 14, 15), start=14):
        span(y, 6, fold, mint_light)
        span(y, fold, 32 - fold, crease)
        if y < 17:
            span(y, fold + 1, 31 - fold, ivory)
        elif y < 20:
            span(y, fold + 1, 31 - fold, paper_shade)
        span(y, 32 - fold, 26, mint_shade)
    span(21, 14, 18, crease)
    span(14, 6, 7, edge)
    span(14, 25, 26, edge)
    span(24, 7, 25, mint_shade)
    span(24, 6, 7, edge)
    span(24, 25, 26, edge)

    # The peach seal is a single warm cluster, reinforced by an offset edge.
    span(19, 14, 18, ink)
    for y in range(20, 23):
        span(y, 13, 19, ink)
        span(y, 14, 18, peach if y != 22 else coral)
    span(20, 15, 17, rgb("ffe2bc"))
    span(23, 14, 18, ink)
    return cells


def chunk(kind: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


def icon_png() -> bytes:
    art = postal_art()
    # A continuous rounded tile keeps the macOS silhouette smooth. The letter
    # artwork above keeps hard, integer pixel edges at full resolution.
    radius = 420
    center = SIZE / 2
    shadow_offset = 10
    axes = [(abs((i + 0.5 - center) / radius)) ** 5 for i in range(SIZE)]
    shadow_axis = [abs((i + 0.5 - center - shadow_offset) / radius) ** 5 for i in range(SIZE)]
    top, bottom = rgb("295b48"), rgb("132e26")
    raw = bytearray()

    for y, (axis_y, shadow_y) in enumerate(zip(axes, shadow_axis)):
        raw.append(0)  # PNG filter: none.
        for x, axis_x in enumerate(axes):
            distance = ((axis_x + axis_y) ** 0.2 - 1) * radius
            alpha = max(0.0, min(1.0, 0.5 - distance))
            pixel = art[y // PIXEL][x // PIXEL]
            if alpha > 0:
                if pixel is None:
                    light = 0.7 * (1 - y / SIZE) + 0.3 * (1 - x / SIZE)
                    rim = max(0.0, 1 + distance / 5)
                    pixel = tuple(
                        round(low + (high - low) * light + (12 * light - 4) * rim)
                        for high, low in zip(top, bottom)
                    )
                if alpha == 1:
                    raw.extend((*pixel, 255))
                    continue

            shadow_distance = ((axis_x + shadow_y) ** 0.2 - 1) * radius
            shadow = 0.13 * math.exp(-0.5 * (max(0.0, shadow_distance) / 15) ** 2)
            coverage = alpha + shadow * (1 - alpha)
            opacity = round(255 * coverage)
            if not opacity or pixel is None:
                raw.extend((0, 0, 0, opacity))
            else:
                composite = tuple(round(value * alpha / coverage) for value in pixel)
                raw.extend((*composite, opacity))

    header = struct.pack(">IIBBBBB", SIZE, SIZE, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"sRGB", b"\0")
        + chunk(b"IDAT", zlib.compress(raw, level=9))
        + chunk(b"IEND", b"")
    )


def main() -> None:
    default_output = Path(__file__).resolve().parents[1] / "assets" / "postroom.png"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, default=default_output)
    args = parser.parse_args()
    args.output.write_bytes(icon_png())


if __name__ == "__main__":
    main()
