#!/usr/bin/env python3
"""Generate the Kestrel brand mark: the SVG source and the PNG app icons.

The geometry lives in one place so the vector logo and the raster icons can
never drift apart. Shapes are plain polygons in a 64x64 grid; the PNGs are
rendered with cairo at 8x and downsampled with a premultiplied Lanczos filter
for clean alpha edges. The icon has a fully transparent background: only the
falcon polygons are drawn.

Usage:
    python3 scripts/generate_kestrel_assets.py
"""

from __future__ import annotations

import os

SS = 8  # supersampling factor for the raster icons
CANVAS_SIZE = 64.0
PADDING = 4.0  # transparent padding kept around the falcon on every side

# Palette
CYAN_LIGHT = (0x38, 0xBD, 0xF8)  # sky-400, lit crest and brow
CYAN_MID = (0x0E, 0xA5, 0xE9)    # sky-500, head
CYAN_DEEP = (0x02, 0x84, 0xC7)   # sky-600, throat and neck
AMBER = (0xF5, 0x9E, 0x0B)       # amber-500, upper beak
AMBER_DEEP = (0xD9, 0x77, 0x06)  # amber-600, hooked lower mandible
EYE = (0x0B, 0x12, 0x20)

# Falcon head in profile, swept crest, hooked beak. All coordinates live in the
# 64x64 design grid and are shared by the SVG and the raster icons.
HEAD = [
    (16, 9), (20, 17), (17, 29), (20, 43), (29, 52), (36, 45),
    (39, 39), (45, 38), (47, 28), (43, 20), (33, 13),
]
HEAD_TOP = [(16, 9), (33, 13), (43, 20), (48, 27), (41, 30), (27, 26), (17, 19)]
HEAD_NECK = [(20, 43), (29, 52), (36, 45), (39, 39), (32, 40), (25, 44)]
BEAK_UPPER = [(46, 25), (59, 31), (52, 36), (46, 31)]
BEAK_LOWER = [(46, 31), (52, 36), (45, 37), (43, 34)]
EYE_SLIT = [(31, 27), (34.6, 26), (33.8, 30), (31, 30.4)]


def fit_polygons(polygons):
    """Scale and center the combined geometry inside the 64x64 canvas.

    The original polygons span a 43x43 box; this fits them to 56x56 centered
    at (32, 32) so the mark keeps 4px of transparent padding on every side.
    The rounded coordinates are shared by the SVG and cairo renderers.
    """
    xs = [x for points in polygons.values() for x, _ in points]
    ys = [y for points in polygons.values() for _, y in points]
    min_x, max_x = min(xs), max(xs)
    min_y, max_y = min(ys), max(ys)
    span = max(max_x - min_x, max_y - min_y)
    scale = (CANVAS_SIZE - 2 * PADDING) / span
    center_x = (min_x + max_x) / 2
    center_y = (min_y + max_y) / 2
    return {
        name: [
            (
                round((x - center_x) * scale + CANVAS_SIZE / 2, 3),
                round((y - center_y) * scale + CANVAS_SIZE / 2, 3),
            )
            for x, y in points
        ]
        for name, points in polygons.items()
    }


FALCON = fit_polygons(
    {
        "BEAK_LOWER": BEAK_LOWER,
        "BEAK_UPPER": BEAK_UPPER,
        "HEAD": HEAD,
        "HEAD_TOP": HEAD_TOP,
        "HEAD_NECK": HEAD_NECK,
        "EYE_SLIT": EYE_SLIT,
    }
)


def hexcolor(color):
    return "#{:02X}{:02X}{:02X}".format(*color)


def svg_polygon(points):
    return " ".join(f"{x:g},{y:g}" for x, y in points)


def svg_document():
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64" role="img" aria-label="Kestrel">
  <polygon points="{svg_polygon(FALCON["BEAK_LOWER"])}" fill="{hexcolor(AMBER_DEEP)}"/>
  <polygon points="{svg_polygon(FALCON["BEAK_UPPER"])}" fill="{hexcolor(AMBER)}"/>
  <polygon points="{svg_polygon(FALCON["HEAD"])}" fill="{hexcolor(CYAN_MID)}"/>
  <polygon points="{svg_polygon(FALCON["HEAD_TOP"])}" fill="{hexcolor(CYAN_LIGHT)}"/>
  <polygon points="{svg_polygon(FALCON["HEAD_NECK"])}" fill="{hexcolor(CYAN_DEEP)}"/>
  <polygon points="{svg_polygon(FALCON["EYE_SLIT"])}" fill="{hexcolor(EYE)}"/>
</svg>
"""


def polygon(cr, points, color):
    cr.move_to(*points[0])
    for point in points[1:]:
        cr.line_to(*point)
    cr.close_path()
    cr.set_source_rgb(*(channel / 255 for channel in color))
    cr.fill()


def draw(cr):
    polygon(cr, FALCON["BEAK_LOWER"], AMBER_DEEP)
    polygon(cr, FALCON["BEAK_UPPER"], AMBER)
    polygon(cr, FALCON["HEAD"], CYAN_MID)
    polygon(cr, FALCON["HEAD_TOP"], CYAN_LIGHT)
    polygon(cr, FALCON["HEAD_NECK"], CYAN_DEEP)
    polygon(cr, FALCON["EYE_SLIT"], EYE)


def unpremultiply(image):
    """Convert premultiplied RGBA channels to straight alpha.

    Cairo stores premultiplied BGRA on little-endian hosts. Resampling the
    premultiplied channels keeps antialiased edges clean, but the saved PNG
    must hold straight RGBA or transparent edges pick up a dark halo on light
    and dark taskbars alike.
    """
    from PIL import Image

    source = image.load()
    width, height = image.size
    result = Image.new("RGBA", (width, height))
    target = result.load()
    for y in range(height):
        for x in range(width):
            r, g, b, a = source[x, y]
            if a > 0:
                scale = 255.0 / a
                r = min(255, round(r * scale))
                g = min(255, round(g * scale))
                b = min(255, round(b * scale))
            else:
                r = g = b = 0
            target[x, y] = (r, g, b, a)
    return result


def render_png(size):
    import cairo
    from PIL import Image

    surface = cairo.ImageSurface(cairo.FORMAT_ARGB32, size * SS, size * SS)
    cr = cairo.Context(surface)
    cr.scale(size * SS / 64, size * SS / 64)
    draw(cr)
    surface.flush()

    # Cairo stores premultiplied BGRA on little-endian hosts; resampling the
    # premultiplied channels keeps the antialiased edges free of dark halos.
    image = Image.frombytes(
        "RGBA",
        (size * SS, size * SS),
        bytes(surface.get_data()),
        "raw",
        "BGRA",
        surface.get_stride(),
    )
    resized = image.resize((size, size), Image.LANCZOS)
    return unpremultiply(resized)


def png_bytes(image):
    from io import BytesIO

    buffer = BytesIO()
    image.save(buffer, format="PNG", optimize=True)
    return buffer.getvalue()


def write(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    mode = "wb" if isinstance(data, bytes) else "w"
    with open(path, mode) as handle:
        handle.write(data)
    print(f"wrote {path}")


def dib_frame(image, size):
    """Encode a 32-bit BGRA BMP/DIB icon frame with a 1-bit AND mask."""
    import struct

    pixels = image.convert("RGBA").load()

    pixel_data = bytearray()
    for y in range(size - 1, -1, -1):  # bottom-up rows
        for x in range(size):
            r, g, b, a = pixels[x, y]
            pixel_data += bytes((b, g, r, a))

    mask_stride = ((size + 31) // 32) * 4
    mask_data = bytearray()
    for y in range(size - 1, -1, -1):  # bottom-up rows
        row = bytearray(mask_stride)
        for x in range(size):
            if pixels[x, y][3] == 0:
                row[x // 8] |= 0x80 >> (x % 8)
        mask_data += row

    header = struct.pack(
        "<IiiHHIIiiII",
        40,  # biSize: BITMAPINFOHEADER
        size,  # biWidth
        size * 2,  # biHeight: XOR bitmap + AND mask
        1,  # biPlanes
        32,  # biBitCount
        0,  # biCompression: BI_RGB
        len(pixel_data) + len(mask_data),  # biSizeImage
        0,  # biXPelsPerMeter
        0,  # biYPelsPerMeter
        0,  # biClrUsed
        0,  # biClrImportant
    )
    return header + bytes(pixel_data) + bytes(mask_data)


def ico_bytes(sizes=(16, 24, 32, 48, 64, 256)):
    """Pack multi-resolution frames into a standard Windows .ico.

    Small frames use 32-bit BGRA BMP/DIB payloads because every Windows icon
    consumer (LoadImageW, DWM taskbar previews, Alt-Tab, Explorer) understands
    them. The 256px frame stays PNG-compressed.
    """
    import struct

    frames = []
    for size in sizes:
        image = render_png(size)
        if size <= 64:
            data = dib_frame(image, size)
        else:
            data = png_bytes(image)
        frames.append((size, data))

    header = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    entries = []
    payloads = []
    for size, data in frames:
        dim = 0 if size >= 256 else size
        entries.append(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset))
        payloads.append(data)
        offset += len(data)
    return header + b"".join(entries) + b"".join(payloads)


def main():
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    write(os.path.join(root, "crates/ui/assets/kestrel-logo.svg"), svg_document())

    for size in (32, 64):
        write(
            os.path.join(root, f"crates/app/assets/kestrel-icon-{size}.png"),
            png_bytes(render_png(size)),
        )

    write(
        os.path.join(root, "crates/app/assets/kestrel.ico"),
        ico_bytes(),
    )


if __name__ == "__main__":
    main()
