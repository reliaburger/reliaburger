"""Build the explainer bible PDF: README.md + character sheets -> HTML -> PDF (Chrome headless).

usage: python build_bible.py <README.md> <images dir> <out dir>
images dir holds <key>_<n>.png (n = 1..4); picks.txt lines "key n" choose the hero.
"""
import base64, pathlib, re, subprocess, sys
import markdown

readme, imgdir, outdir = map(pathlib.Path, sys.argv[1:4])
outdir.mkdir(parents=True, exist_ok=True)

KEYS = [  # key, marker (regex on rendered HTML, image goes BEFORE it), caption
    ("miko", r"<h3>Miko</h3>", "Miko"),
    ("mark", r"<h3>Mark</h3>", "Mark"),
    ("aleksandra", r"<h3>Aleksandra</h3>", "Aleksandra"),
    ("rod", r"<h3>Rodrigo</h3>", "Rodrigo"),
    ("robot", r"<h3>Scrappy, the robot</h3>", "Scrappy"),
    ("capybara", r"<h3>Gravy, the capybara</h3>", "Gravy"),
]

picks = {}
pf = imgdir / "picks.txt"
if pf.exists():
    for line in pf.read_text().split("\n"):
        if line.strip():
            k, n = line.split()
            picks[k] = int(n)


def uri(p):
    return "data:image/jpeg;base64," + base64.b64encode(p.read_bytes()).decode()


def jpg(key, n):
    """Compressed JPEG copy, so the PDF stays small."""
    from PIL import Image
    src = imgdir / f"{key}_{n}.png"
    if not src.exists():
        return None
    dst = outdir / "_img" / f"{key}_{n}.jpg"
    dst.parent.mkdir(exist_ok=True)
    im = Image.open(src).convert("RGB")
    im.thumbnail((2000, 2000))
    im.save(dst, quality=86)
    return dst


md = readme.read_text(encoding="utf-8")
md = md.split("\n", 1)[1]  # title goes on the cover
intro, md = md.split("\n---\n", 1)  # the intro goes on the cover too
intro_html = markdown.markdown(intro)
md = re.sub(r"^## [0-9]+[.] ", "## ", md, flags=re.M)  # the CSS numbers sections
body = markdown.markdown(md, extensions=["tables", "fenced_code"])

for key, marker, cap in KEYS:
    p = jpg(key, picks.get(key, 1))
    if not p:
        continue
    fig = (f'<figure class="sheet"><img src="{uri(p)}"><figcaption>'
           f'<span class="mono">CHARACTER SHEET</span> {cap}</figcaption></figure>')
    if key in ("robot", "capybara"):
        body = re.sub(marker, lambda m: m.group(0) + fig, body, count=1)
    else:
        body = re.sub(marker, lambda m: fig + m.group(0), body, count=1)

# Appendix: every variation, so the team can pick.
alts = []
for key, _, cap in KEYS:
    imgs = [jpg(key, n) for n in range(1, 5)]
    imgs = [i for i in imgs if i]
    if not imgs:
        continue
    cells = "".join(f'<div><img src="{uri(i)}"><span class="mono">{key.upper()} {n}</span></div>'
                    for n, i in enumerate(imgs, 1))
    alts.append(f'<section class="alts"><h3>{cap}: all variations</h3><div class="grid">{cells}</div></section>')

cover_img = jpg("robot", picks.get("robot", 1))
cover = f"""
<section class="cover">
  <div class="mast"><span class="logo"><b>r/</b></span> reliaburger <span class="right mono">MARKETING / EXPLAINER</span></div>
  <p class="eyebrow mono">THE EXPLAINER FILM SERIES &nbsp;·&nbsp; SERIES BIBLE</p>
  <h1>A night at the pub</h1>
  <div class="lede">{intro_html}</div>
  {f'<img class="hero" src="{uri(cover_img)}">' if cover_img else ''}
  <p class="meta mono">FIRST DRAFT · 28 NOVEMBER 2026 · AGAINST 0.3.3 · CHARACTER SHEETS: FIRST PASS, NOT LIKENESSES</p>
</section>"""

css = """
@page { size: A4; margin: 16mm 16mm 18mm; }
:root { --paper:#FAFBF9; --ink:#181B19; --muted:#555E57; --line:#D6DDD6; --rust:#A83B15; --orange:#F49463; }
html { background: var(--paper); }
body { font-family: Arial, Helvetica, sans-serif; color: var(--ink); font-size: 10.2pt; line-height: 1.5; background: var(--paper); }
.mono, code { font-family: Consolas, "SFMono-Regular", monospace; }
h1 { font-size: 40pt; letter-spacing: -1px; margin: 4mm 0 4mm; line-height: 1.05; }
h2 { font-size: 18pt; margin: 0 0 4mm; padding-top: 3mm; border-top: 1px solid var(--line); break-before: page; }
h2::before { content: counter(sec, decimal-leading-zero) " / "; counter-increment: sec; color: var(--rust); font-family: Consolas, monospace; font-size: 13pt; }
body { counter-reset: sec; }
h3 { font-size: 12.5pt; margin: 6mm 0 2mm; color: var(--ink); }
hr { display: none; }
a { color: var(--rust); }
code { font-size: 9pt; color: var(--rust); }
pre { background: var(--ink); color: var(--paper); padding: 4mm; border-radius: 2mm; font-size: 8.5pt; }
pre code { color: var(--paper); }
table { width: 100%; border-collapse: collapse; margin: 3mm 0 5mm; font-size: 8.8pt; break-inside: auto; }
th { text-align: left; font-family: Consolas, monospace; font-size: 7.5pt; letter-spacing: .08em; text-transform: uppercase; color: var(--muted); border-bottom: 1.5px solid var(--ink); padding: 1.5mm 2mm; }
td { border-bottom: 1px solid var(--line); padding: 1.8mm 2mm; vertical-align: top; }
tr { break-inside: avoid; }
ul { padding-left: 5mm; } li { margin: .6mm 0; }
strong { color: var(--ink); }
figure.sheet { margin: 4mm 0 4mm; break-inside: avoid; }
figure.sheet img { width: 100%; border-radius: 2mm; border: 1px solid var(--line); }
figcaption { font-size: 9pt; color: var(--muted); margin-top: 1.5mm; }
figcaption .mono { color: var(--rust); font-size: 7.5pt; letter-spacing: .1em; margin-right: 2mm; }
.cover { break-after: page; }
.mast { display: flex; align-items: center; gap: 2.5mm; font-family: Consolas, monospace; font-size: 11pt; border-bottom: 1px solid var(--line); padding-bottom: 3mm; }
.logo { background: var(--ink); color: var(--orange); width: 8mm; height: 8mm; display: inline-flex; align-items: center; justify-content: center; font-size: 10pt; }
.right { margin-left: auto; color: var(--muted); font-size: 8pt; letter-spacing: .12em; }
.eyebrow { color: var(--rust); font-size: 8.5pt; letter-spacing: .16em; margin-top: 10mm; }
.lede { font-size: 11.5pt; color: var(--muted); max-width: 150mm; }
.hero { width: 100%; margin-top: 6mm; border-radius: 2mm; border: 1px solid var(--line); }
.meta { font-size: 7.5pt; letter-spacing: .1em; color: var(--muted); margin-top: 5mm; }
.appendix h2 { counter-increment: none; } .appendix h2::before { content: "A / "; }
.alts { break-inside: avoid; margin-bottom: 6mm; }
.grid { display: grid; grid-template-columns: 1fr 1fr; gap: 3mm; }
.grid img { width: 100%; border: 1px solid var(--line); border-radius: 1.5mm; }
.grid span { display: block; font-size: 7pt; color: var(--muted); letter-spacing: .1em; }
"""

html = f"""<!DOCTYPE html><html lang="en-GB"><head><meta charset="utf-8"><title>Reliaburger explainer: series bible</title>
<style>{css}</style></head><body>{cover}{body}
<div class="appendix"><h2>Character variations</h2><p>Every first-pass variation from Nano Banana, numbered, so the team can pick a favourite per character. These are style and character studies, not likenesses: the likeness pass comes from photos each person chooses.</p>{''.join(alts)}</div>
</body></html>"""

out_html = outdir / "explainer-bible.html"
out_html.write_text(html, encoding="utf-8")
chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe"
pdf = outdir / "Reliaburger explainer - series bible.pdf"
subprocess.run([chrome, "--headless=new", "--disable-gpu", "--no-pdf-header-footer",
                f"--print-to-pdf={pdf}", out_html.as_uri()], check=True, capture_output=True, timeout=180)
print(pdf, pdf.stat().st_size)
