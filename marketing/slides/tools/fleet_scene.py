#!/usr/bin/env python3
"""Cut-outs for the fleet slide: keys the green out of a generated picture.

    python3 marketing/slides/tools/fleet_scene.py whole picture.png
        the whole group as one cut-out: assets/fleet.webp (what the slide shows)

    python3 marketing/slides/tools/fleet_scene.py cut sheet.png name1,name2,...
        each free-standing piece of a sheet into fleet/, named in reading order
        (the spare ships, creatures and crew kept there)

The generated pictures are kept, green and all, in originals/fleet-*.webp.
Needs Pillow and numpy.
"""
import pathlib
import sys

import numpy as np
from PIL import Image

ROOT = pathlib.Path(__file__).resolve().parents[1]
SRC = ROOT / "fleet"
OUT = ROOT / "assets"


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
    rgba = key(Image.open(sys.argv[2]))
    arr = np.array(rgba)
    arr[..., 1] = np.minimum(arr[..., 1], np.maximum(arr[..., 0], arr[..., 2]))  # no green left in smoke and rigging
    rgba = Image.fromarray(arr)
    box = rgba.getchannel("A").point(lambda v: 255 if v > 24 else 0).getbbox()
    pad = rgba.width // 100
    rgba = rgba.crop((max(0, box[0] - pad), max(0, box[1] - pad), min(rgba.width, box[2] + pad), min(rgba.height, box[3] + pad)))
    rgba.save(OUT / "fleet.webp", quality=90, method=6)
    print("fleet", rgba.size)


if __name__ == "__main__":
    main()
