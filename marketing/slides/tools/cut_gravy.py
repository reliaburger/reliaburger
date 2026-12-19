import sys
from PIL import Image
src, names, out = sys.argv[1], sys.argv[2].split(','), sys.argv[3]
im = Image.open(src).convert('RGBA'); W, H = im.size
a = im.getchannel('A').point(lambda v: 255 if v > 40 else 0)
small = a.resize((W//4, H//4)); px = small.load(); w, h = small.size
seen = [[False]*w for _ in range(h)]; comps = []
for y in range(h):
    for x in range(w):
        if px[x, y] and not seen[y][x]:
            st = [(x, y)]; seen[y][x] = True; x0 = x1 = x; y0 = y1 = y; n = 0
            while st:
                cx, cy = st.pop(); n += 1
                x0 = min(x0, cx); x1 = max(x1, cx); y0 = min(y0, cy); y1 = max(y1, cy)
                for dx in (-3,-2,-1,0,1,2,3):
                    for dy in (-3,-2,-1,0,1,2,3):
                        nx, ny = cx+dx, cy+dy
                        if 0 <= nx < w and 0 <= ny < h and px[nx, ny] and not seen[ny][nx]:
                            seen[ny][nx] = True; st.append((nx, ny))
            if n > 150: comps.append((x0*4, y0*4, x1*4+4, y1*4+4))
rows = sorted(comps, key=lambda b: (0 if (b[1]+b[3])/2 < H/2 else 1, b[0]))
print(len(rows), 'poses', rows)
for name, (x0, y0, x1, y1) in zip(names, rows):
    pad = 10
    c = im.crop((max(0, x0-pad), max(0, y0-pad), min(W, x1+pad), min(H, y1+pad)))
    c = c.resize((c.width*2, c.height*2), Image.LANCZOS)
    c.save(f'{out}/{name}.webp', quality=90, method=6)
