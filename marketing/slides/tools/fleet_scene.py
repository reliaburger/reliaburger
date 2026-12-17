#!/usr/bin/env python3
"""The fleet scene: one over-complicated clay ship and everything it needs.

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
from PIL import Image, ImageEnhance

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


def put(canvas, name, x, base, height=None, width=None, flip=False, turn=0, sink=0.0):
    """x = centre, base = where the piece stands. sink cuts that share off the bottom (it's under water)."""
    im = fitted(name, height and height * SCALE, width and width * SCALE, flip, turn)
    if sink:
        im = im.crop((0, 0, im.width, round(im.height * (1 - sink))))
    canvas.alpha_composite(im, (round(x * SCALE - im.width / 2), round(base * SCALE - im.height)))


def waves(canvas, top, height, shift=0, flip=False, shade=1.0):
    """A band of sea right across, its crests at `top`."""
    sea = piece("sea")
    if flip:
        sea = sea.transpose(Image.FLIP_LEFT_RIGHT)
    k = height * SCALE / sea.height
    sea = sea.resize((round(sea.width * k), round(sea.height * k)), Image.LANCZOS)
    if shade != 1.0:
        r, g, b, a = sea.split()
        sea = Image.merge("RGBA", (*ImageEnhance.Brightness(Image.merge("RGB", (r, g, b))).enhance(shade).split(), a))
    x = -round((shift * SCALE) % sea.width)
    mirror = sea.transpose(Image.FLIP_LEFT_RIGHT)
    n = 0
    while x < canvas.width:
        canvas.alpha_composite(sea if n % 2 == 0 else mirror, (x, round(top * SCALE)))
        x += sea.width
        n += 1


def on_ship(canvas, box, name, sx, sy, sh, **kw):
    """Place by the ship's own percentages: sx, sy = where the feet are, sh = height."""
    x0, y0, w, h = box
    put(canvas, name, x0 + w * sx / 100, y0 + h * sy / 100, height=h * sh / 100, **kw)


CREW = [
    # name, x%, feet y%, height%, options
    ("containers", 13, 35.5, 15, {}),
    ("megaphone", 33, 21.5, 12, {}),
    ("torch", 39.5, 22, 11, {}),
    ("lookout", 50.7, 23.5, 10, {}),
    ("falcon", 68.2, 28, 10, {}),
    ("monkey", 57.5, 33, 12, {"turn": 12}),
    ("map", 62, 39.5, 13, {}),
    ("loki", 55, 47, 12, {}),
    ("clerk", 22, 34.5, 13, {}),
    ("wheel", 6.5, 42, 10, {}),
    ("hound", 16.5, 22, 8, {"flip": True}),
    ("welder", 43, 53, 11, {}),
    ("mop", 9, 61, 12, {}),
    ("crate", 73, 51, 13, {}),
    ("guard", 80.5, 50.5, 13, {}),
    ("spyglass", 71.5, 39.5, 11, {"flip": True}),
    ("barrel", 79, 72, 10, {}),
    ("helm", 89, 72, 36, {"flip": True}),
]


def wide():
    W, H = 3600, 1300
    c = Image.new("RGBA", (round(W * SCALE), round(H * SCALE)), (0, 0, 0, 0))
    ship_w = 1800
    ship_h = ship_w * piece("ship").height / piece("ship").width
    box = (900, 0, ship_w, ship_h)
    # far back: what stands in the sea behind everything
    put(c, "lighthouse", 170, 1000, height=700)
    put(c, "crane", 560, 960, height=520)
    put(c, "sailboat", 3400, 930, height=480, flip=True)
    put(c, "steamer", 2900, 900, height=300, flip=True)
    waves(c, 800, 300, shift=400, flip=True, shade=0.92)
    put(c, "ship", box[0] + ship_w / 2, box[1] + ship_h, width=ship_w)
    for name, sx, sy, sh, kw in CREW:
        on_ship(c, box, name, sx, sy, sh, **kw)
    put(c, "bee", 2100, 150, height=150)
    # the fleet, row by row towards the front, a band of sea between the rows
    put(c, "fireboat", 3080, 1010, height=330, flip=True)
    put(c, "pilot", 520, 995, height=260)
    put(c, "patrol", 3420, 990, height=240, flip=True)
    put(c, "buoy", 935, 990, height=240)
    waves(c, 930, 320, shift=120)
    put(c, "tug", 780, 1135, height=300)
    put(c, "barge", 2570, 1130, height=280, flip=True)
    put(c, "raft", 1330, 1130, height=280)
    put(c, "dinghy", 2230, 1105, height=190)
    put(c, "rowboat", 1770, 1110, height=200)
    put(c, "submarine", 3000, 1115, height=220, flip=True)
    put(c, "whale", 330, 1150, width=620)
    waves(c, 1060, 300, shift=900, flip=True, shade=1.06)
    put(c, "squid", 3330, 1330, height=480)
    put(c, "octopus", 2030, 1270, height=300)
    put(c, "crab", 1100, 1240, height=200)
    waves(c, 1180, 260, shift=1500)
    return c


def tall():
    W, H = 2000, 1450
    c = Image.new("RGBA", (round(W * SCALE), round(H * SCALE)), (0, 0, 0, 0))
    ship_w = 1640
    ship_h = ship_w * piece("ship").height / piece("ship").width
    box = (180, 60, ship_w, ship_h)
    put(c, "lighthouse", 120, 1000, height=640)
    put(c, "sailboat", 1820, 930, height=400, flip=True)
    waves(c, 780, 300, shift=400, flip=True, shade=0.92)
    put(c, "ship", box[0] + ship_w / 2, box[1] + ship_h, width=ship_w)
    for name, sx, sy, sh, kw in CREW:
        on_ship(c, box, name, sx, sy, sh, **kw)
    put(c, "bee", 1250, 170, height=150)
    put(c, "crane", 200, 1030, height=470)
    put(c, "steamer", 1790, 985, height=300, flip=True)
    put(c, "pilot", 590, 975, height=260)
    put(c, "patrol", 1010, 970, height=240)
    put(c, "buoy", 1380, 970, height=240)
    waves(c, 910, 320, shift=120)
    put(c, "fireboat", 1500, 1140, height=330, flip=True)
    put(c, "tug", 430, 1135, height=300)
    put(c, "raft", 930, 1130, height=280)
    waves(c, 1060, 300, shift=900, flip=True, shade=1.06)
    put(c, "whale", 330, 1310, width=620)
    put(c, "barge", 1660, 1280, height=280, flip=True)
    put(c, "dinghy", 1220, 1260, height=190)
    put(c, "rowboat", 830, 1260, height=200)
    waves(c, 1210, 300, shift=300)
    put(c, "submarine", 620, 1385, height=220)
    put(c, "squid", 1760, 1480, height=480)
    put(c, "octopus", 1250, 1410, height=300)
    put(c, "crab", 170, 1395, height=200)
    waves(c, 1320, 300, shift=1500, flip=True)
    return c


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
