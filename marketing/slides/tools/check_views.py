#!/usr/bin/env python3
"""Look at every slide in both shapes: 16:9 and half a Mac screen.

    python3 marketing/slides/tools/check_views.py [deck ...] [--shots folder]

Run build.py first. Each slide is opened in headless Chrome (throwaway
profile) at the sizes below and measured: nothing may spill out of the slide,
nothing may be cut off sideways, and Gravy may not stand on the words. Exits 1
if a slide fails. --shots also saves one contact sheet per deck and shape, to
look at: a slide can fit and still be ugly. Standard library only.
"""
import html
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile

OUT = pathlib.Path(__file__).resolve().parents[3] / "docs" / "website" / "assets" / "media"
CHROME = os.environ.get("CHROME", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
# The page area a browser window really leaves, in points.
VIEWS = {
    "16x9": (1600, 900),
    "split-mbp14": (751, 860),        # 14-inch MacBook Pro, Split View, half
    "split-mbp14-bare": (751, 945),   # the same without the browser's toolbar
    "split-mbp16": (859, 990),        # 16-inch MacBook Pro, half
    "split-monitor": (960, 930),      # a 1920 x 1080 monitor, half
    "split-two-thirds": (1000, 860),  # 14-inch, the bigger side of a 2/3 split
    "16x10": (1512, 945),             # 14-inch MacBook Pro, full screen
    "tiled-two-thirds": (1008, 783),  # 14-inch, 2/3 tiled, menu bar and Dock showing
    "split-third": (500, 858),        # 14-inch, a third: Chrome's narrowest window
    "phone": (390, 664),              # an iPhone with Safari's bars showing; slides scroll
}
SHOTS = ("16x9", "split-mbp14", "split-monitor", "phone")

MEASURE = """<style>*,*::before,*::after{animation:none!important;transition:none!important}</style><script>
window.addEventListener("load", function () { setTimeout(function () {
  var bad = [];
  var slides = [].slice.call(document.querySelectorAll(".slide"));
  slides.forEach(function (slide, i) {
    slides.forEach(function (s) { s.classList.toggle("current", s === slide); });
    var body = slide.querySelector(".body"), box = body.getBoundingClientRect();
    var foot = slide.querySelector(".bottom").getBoundingClientRect();
    var gravy = slide.querySelector(".gravy img"), g = gravy && gravy.getBoundingClientRect();
    var top = 0, down = 0, side = 0, left = 0, out = 0, small = 99, onGravy = false;
    var bubble = slide.querySelector(".bubble"), says = bubble && bubble.getBoundingClientRect();
    var found = {}, lines = [], onBubble = false;
    var pictures = [].slice.call(body.querySelectorAll("img")).filter(function (e) { return e !== gravy; }).map(function (e) { return e.getBoundingClientRect(); });
    var hits = function (a, b, by) { return Math.min(a.right, b.right) - Math.max(a.left, b.left) > by && Math.min(a.bottom, b.bottom) - Math.max(a.top, b.top) > by; };
    var walker = document.createTreeWalker(body, NodeFilter.SHOW_TEXT), node, range = document.createRange();
    var rects = [].slice.call(body.querySelectorAll("img:not(.tower img):not(.L-panorama img), .card, .cmds, .qr, table, .label-box, .zero"))
      .filter(function (e) { return e !== gravy; }).map(function (e) { return e.getBoundingClientRect(); });
    var tower = body.querySelector(".tower"); // the burger was the step bar: it may stand in the bar's row, not above it
    if (tower) top = Math.max(0, slide.querySelector(".steps").getBoundingClientRect().top - tower.getBoundingClientRect().top);
    while ((node = walker.nextNode())) {
      if (!node.data.trim() || node.parentNode.closest(".gravy, .hint")) continue;
      range.selectNodeContents(node);
      small = Math.min(small, parseFloat(getComputedStyle(node.parentNode).fontSize));
      var own = node.parentNode.closest(".card, .cmds, .label-box, .zero, .qr");
      if (own) [].forEach.call(range.getClientRects(), function (r) {
        var o = own.getBoundingClientRect(); out = Math.max(out, r.right - o.right, r.bottom - o.bottom); });
      var drawn = [].slice.call(range.getClientRects()).filter(function (r) { return r.width > 1; }), from = node.parentNode;
      rects = rects.concat(drawn);
      var block = from.closest("p, li, h1, h2, h3, td, th, .cmd, .title, .head b, .head span, .tags span") || from;
      drawn.forEach(function (r) { lines.push({ r: r, block: block, text: node.data.trim().slice(0, 24) }); });
      // "$48.0" on one line and "0" on the next.
      if (from.closest("td")) (node.data.match(/\S+/g) || []).forEach(function (word) {
        if (word.length > 14 || /[-\/]/.test(word)) return;
        var at = node.data.indexOf(word), tops = {};
        range.setStart(node, at); range.setEnd(node, at + word.length);
        [].forEach.call(range.getClientRects(), function (r) { tops[Math.round(r.top)] = 1; });
        if (Object.keys(tops).length > 1) found["a word broken in two: " + word] = 1;
      });
    }
    lines.forEach(function (a, n) {
      for (var m = n + 1; m < lines.length; m++) {
        var b = lines[m];
        if (a.block.contains(b.block) || b.block.contains(a.block)) continue;
        if (Math.min(a.r.right, b.r.right) - Math.max(a.r.left, b.r.left) > 3 &&
            Math.min(a.r.bottom, b.r.bottom) - Math.max(a.r.top, b.r.top) > 0.35 * Math.min(a.r.height, b.r.height)) found["text on text: " + a.text + " / " + b.text] = 1;
      }
      pictures.forEach(function (r) { if (hits(r, a.r, 4)) found["a picture on the words: " + a.text] = 1; });
    });
    rects.forEach(function (r) {
      if (!r.width) return;
      left = Math.max(left, box.left - r.left);
      top = Math.max(top, box.top - r.top); down = Math.max(down, r.bottom - foot.top);
      side = Math.max(side, r.right - box.right);
      if (g && r.left < g.right - 8 && r.right > g.left + 8 && r.top < g.bottom - 8 && r.bottom > g.top + 8) onGravy = true;
      if (says && says.width && hits(says, r, 8)) onBubble = true;
    });
    // Text rules: no word alone on the last line, no line ending on the first word of a sentence.
    [].forEach.call(body.querySelectorAll("p, li, h1, h2, h3"), function (el) {
      if (el.closest(".cmds, .gravy, .hint, table") || el.querySelector("p, li")) return;
      var tw = document.createTreeWalker(el, NodeFilter.SHOW_TEXT), n, words = [], open = true;
      while ((n = tw.nextNode())) {
        var re = /\S+/g, m;
        while ((m = re.exec(n.data))) {
          range.setStart(n, m.index); range.setEnd(n, m.index + m[0].length);
          var box = range.getClientRects()[0];
          if (!box || !box.width) continue;
          if (m.index === 0 && !open && words.length) words[words.length - 1].t += m[0]; // "homelabs" + ":" across a bold
          else words.push({ t: m[0], y: box.top + box.height / 2 });
        }
        open = !n.data.length || /\s$/.test(n.data);
      }
      var rows = [];
      words.forEach(function (w) {
        var row = rows[rows.length - 1];
        if (row && Math.abs(row[row.length - 1].y - w.y) < 8) row.push(w); else rows.push([w]);
      });
      if (rows.length < 2) return;
      var tail = rows[rows.length - 1];
      if (tail.length === 1 && tail[0].t.length < 14) found["a word alone on the last line: " + tail[0].t] = 1;
      var flat = [].concat.apply([], rows), at = 0;
      rows.slice(0, -1).forEach(function (row) {
        at += row.length;
        var end = flat[at - 1], before = flat[at - 2];
        if (before && /[.!?:]["'\u201d\u2019)]*$/.test(before.t) && !/[.!?:]["'\u201d\u2019)]*$/.test(end.t)) found["a sentence opens at a line's end: " + end.t] = 1;
      });
    });
    var why = Object.keys(found);
    if (top > 2) why.push("over the top by " + Math.round(top) + "px");
    if (down > 2) why.push("over the bottom by " + Math.round(down) + "px");
    if (side > 2) why.push("cut off sideways by " + Math.round(side) + "px");
    if (left > 2) why.push("cut off on the left by " + Math.round(left) + "px");
    if (out > 2) why.push("words run out of their own box by " + Math.round(out) + "px");
    if (small < 8) why.push("type of " + small.toFixed(1) + "px: nobody reads that on a call");
    var head = body.querySelector("h1, h2");
    if (window.name === "phone" && head && head.getBoundingClientRect().width < slide.clientWidth * 0.6) why.push("squashed into a narrow column");
    var last = null;
    [].forEach.call(body.children, function (e) {
      if (getComputedStyle(e).position === "absolute" || e.matches("img.art")) return;
      var r = e.getBoundingClientRect();
      if (last && r.height && r.top < last - 2) why.push("blocks overlap by " + Math.round(last - r.top) + "px");
      if (r.height) last = r.bottom;
    });
    [].forEach.call(slide.querySelectorAll("img"), function (p) { if (!p.naturalWidth) why.push("missing picture " + p.getAttribute("src")); });
    if (onGravy) why.push("Gravy stands on the content");
    if (onBubble) why.push("the speech bubble covers the content");
    var size = parseFloat(body.style.fontSize || "1");
    if (size < 0.7) why.push("too full: the type had to shrink to " + Math.round(size * 100) + "%");
    if (why.length) bad.push([i + 1, why.join(", ")]);
  });
  parent.postMessage({ view: window.name, bad: bad, slides: slides.length }, "*");
}, 300); });
</script>"""


def chrome(page, profile, *args):
    return subprocess.run(
        [CHROME, "--headless=new", "--disable-gpu", "--no-first-run", "--hide-scrollbars",
         "--allow-file-access-from-files", f"--user-data-dir={profile}", *args, page.as_uri()],
        capture_output=True, text=True, timeout=180).stdout


def main():
    args = sys.argv[1:]
    shots = None
    if "--shots" in args:
        at = args.index("--shots")
        shots = pathlib.Path(args[at + 1]).resolve()
        shots.mkdir(parents=True, exist_ok=True)
        del args[at:at + 2]
    decks = args or sorted(p.parent.name for p in OUT.glob("*/index.html"))
    failed = False
    with tempfile.TemporaryDirectory(prefix="slides-views-", ignore_cleanup_errors=True) as tmp:
        tmp = pathlib.Path(tmp)
        for deck in decks:
            folder = OUT / deck
            page = (folder / "index.html").read_text(encoding="utf-8")
            page = page.replace("<head>", f'<head><base href="{folder.as_uri()}/">', 1)
            quiet = MEASURE.split("<script>")[0]
            (tmp / "measure.html").write_text(page.replace("</body>", MEASURE + "</body>"), encoding="utf-8")
            (tmp / "show.html").write_text(page.replace("</body>", quiet + "</body>"), encoding="utf-8")
            frames = "".join(f'<iframe name="{n}" src="measure.html#5" width="{w}" height="{h}"></iframe>' for n, (w, h) in VIEWS.items())
            (tmp / "all.html").write_text(
                "<!doctype html><pre id=out></pre><script>var all=[];addEventListener('message',function(e){all.push(e.data);"
                "document.getElementById('out').textContent=JSON.stringify(all);});</script>" + frames, encoding="utf-8")
            dom = chrome(tmp / "all.html", tmp / "profile", "--virtual-time-budget=8000", "--dump-dom")
            found = re.search(r'<pre id="out">(.*?)</pre>', dom, re.S)
            results = {r["view"]: r for r in json.loads(html.unescape(found.group(1)) or "[]")} if found else {}
            for view in VIEWS:
                if view not in results:
                    print(f"{deck} {view}: not measured")
                    failed = True
                    continue
                bad = results[view]["bad"]
                failed = failed or bool(bad)
                print(f"{deck} {view}: {results[view]['slides']} slides, " + ("OK" if not bad else f"{len(bad)} to fix"))
                for number, why in bad:
                    print(f"    slide {number}: {why}")
            if shots and results:
                count = next(iter(results.values()))["slides"]
                for view in SHOTS:
                    w, h = VIEWS[view]
                    across, scale = (3, 0.4) if view == "16x9" else (6, 0.8) if view == "phone" else (4, 0.6)
                    cells = "".join(
                        f'<div style="width:{w * scale}px;height:{h * scale}px;overflow:hidden;outline:1px solid #999">'
                        f'<iframe src="show.html#{n}" width="{w}" height="{h}" style="border:0;transform:scale({scale});transform-origin:0 0"></iframe></div>'
                        for n in range(1, count + 1))
                    (tmp / "sheet.html").write_text(
                        f'<!doctype html><body style="margin:10px;background:#ccc"><div style="display:grid;gap:10px;grid-template-columns:repeat({across},{w * scale}px)">{cells}</div>', encoding="utf-8")
                    rows = -(-count // across)
                    size = f"{int(across * (w * scale + 10) + 10)},{int(rows * (h * scale + 10) + 110)}"
                    chrome(tmp / "sheet.html", tmp / "profile", "--virtual-time-budget=8000", f"--window-size={size}", f"--screenshot={shots / (deck + '-' + view + '.png')}")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
