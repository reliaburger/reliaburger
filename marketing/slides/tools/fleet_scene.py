#!/usr/bin/env python3
"""The fleet scene: one over-complicated clay ship and everything it needs,
set out like toys on a table: no sea, nothing pasted onto the ship.

    python3 marketing/slides/tools/fleet_scene.py
        builds assets/fleet-wide.webp (the 16:9 slide) and assets/fleet-tall.webp
        (half a screen) from the cut-outs in marketing/slides/fleet/

    python3 marketing/slides/tools/fleet_scene.py cut sheet.png name1,name2,...
        keys the green out of a generated sheet and saves each free-standing
        piece into fleet/, named in reading order

Every piece is its own cut-out, so moving one is a line in the lists below.
The generated sheets are kept, green and all, in originals/fleet-*.webp.
Needs Pillow and numpy.
"""
import pathlib
import sys

import numpy as np
from PIL import Image, ImageDraw, ImageFilter

ROOT = pathlib.Path(__file__).resolve().parents[1]
SRC = ROOT / "fleet"
OUT = ROOT / "assets"
SCALE = 0.85  # of the 3200-wide drawing: enough for a 16:9 slide on a retina screen


def key(im):
    a = np.asarray(im.convert("RGB")).astype(np.float32)
    r, g, b = a[..., 0], a[..., 1], a[..., 2]
    spill = g - np.maximum(r, b)
    alpha = np.clip(1 - (spill - 50) / 70, 0, 1)
    # pull the green cast off the soft edge
    lim = np.maximum(r, b) + 12
    g2 = np.where(alpha < 1, np.minimum(g, lim), g)
    # semi-transparent edge pixels: also drop green that's above the average of r and b
    edge = (alpha > 0) & (alpha < 1)
    g2 = np.where(edge, np.minimum(g2, (r + b) / 2 + 6), g2)
    out = np.dstack([r, g2, b, alpha * 255]).astype(np.uint8)
    return Image.fromarray(out, "RGBA")


def pieces(rgba, gap=3, least=0.0004):
    W, H = rgba.size
    f = max(1, W // 336)
    small = rgba.getchannel("A").point(lambda v: 255 if v > 60 else 0).resize((W // f, H // f), Image.BOX)
    m = np.asarray(small) > 40
    h, w = m.shape
    seen = np.zeros_like(m)
    found = []
    for y in range(h):
        for x in range(w):
            if m[y, x] and not seen[y, x]:
                st = [(x, y)]
                seen[y, x] = True
                x0 = x1 = x
                y0 = y1 = y
                n = 0
                while st:
                    cx, cy = st.pop()
                    n += 1
                    x0, x1, y0, y1 = min(x0, cx), max(x1, cx), min(y0, cy), max(y1, cy)
                    for ny in range(max(0, cy - gap), min(h, cy + gap + 1)):
                        for nx in range(max(0, cx - gap), min(w, cx + gap + 1)):
                            if m[ny, nx] and not seen[ny, nx]:
                                seen[ny, nx] = True
                                st.append((nx, ny))
                if n > least * w * h:
                    found.append((x0 * f, y0 * f, (x1 + 1) * f, (y1 + 1) * f))
    # reading order: rows by vertical centre
    found.sort(key=lambda b: (b[1] + b[3]) / 2)
    rows, row = [], []
    for b in found:
        if row and (b[1] + b[3]) / 2 > row[-1][3] - (row[-1][3] - row[-1][1]) * 0.25:
            rows.append(row)
            row = []
        row.append(b)
    if row:
        rows.append(row)
    return [b for row in rows for b in sorted(row, key=lambda b: b[0])]


_cache = {}


def piece(name):
    if name not in _cache:
        _cache[name] = Image.open(SRC / f"{name}.webp").convert("RGBA")
    return _cache[name]


def fitted(name, height=None, width=None, flip=False, turn=0):
    im = piece(name)
    if flip:
        im = im.transpose(Image.FLIP_LEFT_RIGHT)
    k = height / im.height if height else width / im.width
    im = im.resize((max(1, round(im.width * k)), max(1, round(im.height * k))), Image.LANCZOS)
    if turn:
        im = im.rotate(turn, expand=True, resample=Image.BICUBIC)
    return im


def stand(canvas, name, x, base, height=None, width=None, flip=False, shadow=True):
    """Put a piece on the table at `base`, with the soft shadow that holds it there."""
    im = fitted(name, height and height * SCALE, width and width * SCALE, flip)
    if not shadow:  # the ship is drawn from above: the row in front holds it down
        canvas.alpha_composite(im, (round(x * SCALE - im.width / 2), round(base * SCALE - im.height)))
        return
    w, h = round(im.width * 0.92), max(6, round(im.width * 0.07))
    pad = h * 2
    shadow = Image.new("L", (w + 2 * pad, h + 2 * pad), 0)
    ImageDraw.Draw(shadow).ellipse((pad, pad, pad + w, pad + h), fill=70)
    shadow = shadow.filter(ImageFilter.GaussianBlur(h * 0.45))
    dark = Image.new("RGBA", shadow.size, (40, 34, 28, 0))
    dark.putalpha(shadow)
    canvas.alpha_composite(dark, (round(x * SCALE - dark.width / 2), round(base * SCALE - dark.height / 2 - h * 0.25)))
    canvas.alpha_composite(im, (round(x * SCALE - im.width / 2), round(base * SCALE - im.height)))


def scene(size, rows):
    canvas = Image.new("RGBA", (round(size[0] * SCALE), round(size[1] * SCALE)), (0, 0, 0, 0))
    for base, row in rows:
        for name, x, kw in row:
            stand(canvas, name, x, base, **kw)
    return canvas


# Rows from the back to the front: (where the row stands, [(piece, centre x, size)]).
# Every piece stands on the table. Nothing is put on the ship: it is busy enough.
def wide():
    return scene((3200, 1090), [
        (850, [
            ("lighthouse", 170, {"height": 600}),
            ("crane", 520, {"height": 470}),
            ("ship", 1500, {"width": 1340, "shadow": False}),
            ("sailboat", 2560, {"height": 500, "flip": True}),
            ("steamer", 2990, {"height": 300, "flip": True}),
        ]),
        (1050, [
            ("whale", 250, {"width": 420}),
            ("tug", 640, {"height": 230}),
            ("crab", 930, {"height": 160}),
            ("clerk", 1150, {"height": 250}),
            ("monkey", 1370, {"height": 240}),
            ("octopus", 1650, {"height": 230}),
            ("helm", 2000, {"height": 430, "flip": True}),
            ("guard", 2270, {"height": 270}),
            ("hound", 2480, {"height": 160, "flip": True}),
            ("submarine", 2740, {"height": 190, "flip": True}),
            ("squid", 3030, {"height": 340}),
        ]),
    ])


def tall():
    return scene((2000, 1740), [
        (985, [
            ("lighthouse", 130, {"height": 470}),
            ("ship", 1040, {"width": 1560, "shadow": False}),
        ]),
        (1350, [
            ("crane", 190, {"height": 380}),
            ("whale", 600, {"width": 400}),
            ("helm", 1020, {"height": 400, "flip": True}),
            ("sailboat", 1420, {"height": 360, "flip": True}),
            ("squid", 1800, {"height": 320}),
        ]),
        (1690, [
            ("tug", 190, {"height": 220}),
            ("crab", 500, {"height": 160}),
            ("clerk", 730, {"height": 250}),
            ("monkey", 950, {"height": 240}),
            ("octopus", 1230, {"height": 230}),
            ("guard", 1500, {"height": 270}),
            ("submarine", 1790, {"height": 190, "flip": True}),
        ]),
    ])


def main():
    if len(sys.argv) > 1 and sys.argv[1] == "cut":
        rgba = key(Image.open(sys.argv[2]))
        names = sys.argv[3].split(",")
        boxes = pieces(rgba)
        print(len(boxes), "pieces for", len(names), "names")
        pad = rgba.width // 150
        for name, (x0, y0, x1, y1) in zip(names, boxes):
            part = rgba.crop((max(0, x0 - pad), max(0, y0 - pad), min(rgba.width, x1 + pad), min(rgba.height, y1 + pad)))
            part.save(SRC / f"{name}.webp", quality=92, method=6)
        return
    for name, make in (("fleet-wide", wide), ("fleet-tall", tall)):
        picture = make()
        picture.save(OUT / f"{name}.webp", quality=86, method=6)
        print(name, picture.size)


if __name__ == "__main__":
    main()
