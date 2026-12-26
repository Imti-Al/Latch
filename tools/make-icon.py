"""Draws the app icon: an open ring (the replay that keeps running) around a record dot.
Writes latch.ico and latch.png to crates/latch-shared/assets. Needs Pillow."""
import io
import pathlib
import struct

from PIL import Image, ImageDraw

OUT = pathlib.Path(__file__).parent.parent / "crates/latch-shared/assets"
TILE, RING, DOT = (36, 116, 214, 255), (255, 255, 255, 255), (255, 255, 255, 255)


def draw(size):
    scale = 8
    n = size * scale
    image = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    pen = ImageDraw.Draw(image)
    edge = 0 if size <= 24 else n * 0.04
    pen.rounded_rectangle((edge, edge, n - edge - 1, n - edge - 1), n * 0.22, fill=TILE)
    radius, width = n * 0.31, n * (0.115 if size <= 24 else 0.09)
    middle = n / 2
    box = (middle - radius, middle - radius, middle + radius, middle + radius)
    pen.arc(box, -20, 270, fill=RING, width=round(width))
    dot = n * 0.12
    pen.ellipse((middle - dot, middle - dot, middle + dot, middle + dot), fill=DOT)
    # The head of the arrow at the open end of the ring.
    top, head = middle - radius + width / 2, n * 0.115
    pen.polygon(((middle, top - head), (middle + head * 1.25, top), (middle, top + head)), fill=RING)
    return image.resize((size, size), Image.LANCZOS)


pictures = []
for size in (16, 20, 24, 32, 40, 48, 64, 256):
    data = io.BytesIO()
    draw(size).save(data, "PNG")
    pictures.append((size, data.getvalue()))
offset = 6 + 16 * len(pictures)
head, body = struct.pack("<HHH", 0, 1, len(pictures)), b""
for size, data in pictures:
    head += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(data), offset + len(body))
    body += data
OUT.mkdir(exist_ok=True)
(OUT / "latch.ico").write_bytes(head + body)
(OUT / "latch.png").write_bytes(pictures[-1][1])
