#!/usr/bin/env python3
"""Build the Reliaburger slide decks and the media timeline.

    python3 marketing/slides/build.py

Every decks/<name>/deck.md becomes docs/website/assets/media/<name>/index.html,
the shared pictures are copied beside them, and docs/website/media/index.html
(reliaburger.com/media) is rewritten from the decks' headers plus timeline.md.

Standard library only. A deck page carries its own CSS and JavaScript, so it
is one HTML file plus the pictures it points at, and it opens from disk.
The deck format is described in README.md.
"""
import hashlib
import html
import pathlib
import re
import shutil
import sys

ROOT = pathlib.Path(__file__).resolve().parent
SITE = ROOT.parent.parent / "docs" / "website"
OUT = SITE / "assets" / "media"
CONTAINERS = {"cards", "cols", "zero", "qrs", "tags", "note", "label"}


def breakable(code):
    """Let a long path or address in `code` wrap after a slash, not mid-word."""
    return re.sub(r"(?<=[^/\s][/@])(?=[\w&])", "<wbr>", code) if len(code) > 24 else code


def with_fences(lines):
    """(line, inside a ``` block) for every line: `---`, `+++` and `### ` mean nothing in code."""
    inside = False
    for line in lines:
        fence = line.strip().startswith("```")
        yield line, inside or fence
        inside ^= fence


def inline(text):
    """Escape a line and apply `code`, **bold**, *italic* and [links](url)."""
    codes = []
    out = html.escape(text, quote=False)
    out = re.sub(r"`([^`]+)`", lambda m: codes.append(m[1]) or f"\0{len(codes) - 1}\0", out)
    out = re.sub(r"\*\*([^*]+)\*\*", r"<b>\1</b>", out)
    out = re.sub(r"(?<![*\w])\*([^*]+)\*(?![*\w])", r"<i>\1</i>", out)
    out = re.sub(r"\[([^\]]+)\]\(([^)]+)\)", lambda m: f'<a href="{m[2]}" target="_blank" rel="noopener">{m[1] if " " in m[1] else breakable(m[1])}</a>', out)
    return re.sub("\0(\\d+)\0", lambda m: f"<code>{breakable(codes[int(m[1])])}</code>", out)


def glue(text):
    """Text rules, done by the engine: a line may not end on the first word of
    a sentence, and the last word of a block may not sit alone. The words that
    would be stranded are tied to their neighbour with a no-break space."""
    words = text.split(" ")
    if len(words) < 3:
        return text
    ties = {len(words) - 2}
    for i in range(len(words) - 2):
        if re.search(r"[.!?:][*)\"'”’]*$", words[i]):
            ties.add(i + 1)
            if len(words[i + 1]) + len(words[i + 2]) <= 7 and i + 3 < len(words):
                ties.add(i + 2)  # "This is for" stays in one piece
    out = words[0]
    for i in range(1, len(words)):
        in_code = " ".join(words[:i]).count("`") % 2 == 1  # a command keeps its plain spaces
        tied = (i - 1) in ties and not in_code and "](" not in words[i - 1] and len(words[i - 1] + words[i]) < 28
        out += ("\u00a0" if tied else " ") + words[i]
    return out


def unbroken(line):
    """A command for the screen: a line may wrap between words, never inside a
    flag (`--` on one line and `laptop` on the next reads as another command)."""
    words = html.escape(line, quote=False).split(" ")
    return " ".join(f'<span class="w">{w}</span>' if "-" in w and len(w) < 40 else w for w in words)


def commands(lines, kind, title):
    """A terminal panel. Every command is a button that copies itself."""
    rows = []
    if title:
        rows.append(f'<div class="title">{inline(title)}</div>')
    if kind in ("paste", "code"):
        text = "\n".join(lines).strip()
        rows.append(
            f'<button class="cmd" type="button" data-copy="{html.escape(text)}">'
            f"<code>{html.escape(text, quote=False)}</code>"
            '<span class="hint">copy</span></button>'
        )
        return f'<div class="cmds {kind}">{"".join(rows)}</div>'
    joined, pending = [], ""
    for line in lines:
        if line.rstrip().endswith("\\"):
            pending += line.rstrip()[:-1].rstrip() + " "
            continue
        joined.append(pending + line.strip() if pending else line)
        pending = ""
    for line in joined:
        if not line.strip():
            continue
        if line.lstrip().startswith("#"):
            rows.append(f'<div class="cmd comment"><code>{html.escape(line.strip(), quote=False)}</code></div>')
            continue
        rows.append(
            f'<button class="cmd" type="button" data-copy="{html.escape(line.strip())}">'
            f'<span class="p">$</span><code>{unbroken(line.strip())}</code>'
            '<span class="hint">copy</span></button>'
        )
    return f'<div class="cmds">{"".join(rows)}</div>'


def table(lines):
    rows = [[c.strip() for c in re.split(r"\|(?=(?:[^`]*`[^`]*`)*[^`]*$)", line.strip().strip("|"))] for line in lines]
    rows = [r for r in rows if not all(re.fullmatch(r":?-+:?", c) for c in r)]
    head, body = rows[0], rows[1:]
    out = ["<table><thead><tr>" + "".join(f"<th>{inline(c)}</th>" for c in head) + "</tr></thead><tbody>"]
    for row in body:
        total = row[0].startswith("=")
        if total:
            row[0] = row[0][1:].strip()
        out.append(('<tr class="total">' if total else "<tr>") + "".join(f"<td>{inline(c)}</td>" for c in row) + "</tr>")
    out.append("</tbody></table>")
    return "".join(out)


def blocks(lines):
    """Turn the body of a slide (or of a container) into HTML."""
    out, i = [], 0
    while i < len(lines):
        line = lines[i]
        stripped = line.strip()
        if not stripped:
            i += 1
        elif stripped.startswith("```"):
            kind, _, title = stripped[3:].partition(" ")
            j = i + 1
            while j < len(lines) and not lines[j].strip().startswith("```"):
                j += 1
            out.append(commands(lines[i + 1:j], kind, title.strip()))
            i = j + 1
        elif stripped.startswith(":::") and stripped[3:].split(" ")[0] in CONTAINERS:
            name, _, arg = stripped[3:].partition(" ")
            j, depth = i + 1, 1
            while j < len(lines):
                inner = lines[j].strip()
                if inner == ":::":
                    depth -= 1
                    if depth == 0:
                        break
                elif inner.startswith(":::"):
                    depth += 1
                j += 1
            out.append(container(name, arg.strip(), lines[i + 1:j]))
            i = j + 1
        elif stripped.startswith("|"):
            j = i
            while j < len(lines) and lines[j].strip().startswith("|"):
                j += 1
            out.append(table(lines[i:j]))
            i = j
        elif stripped.startswith("- "):
            j = i
            items = []
            while j < len(lines) and lines[j].strip().startswith("- "):
                items.append(f"<li>{inline(glue(lines[j].strip()[2:]))}</li>")
                j += 1
            out.append("<ul>" + "".join(items) + "</ul>")
            i = j
        elif re.match(r"\d+\. ", stripped):
            j = i
            items = []
            while j < len(lines) and re.match(r"\d+\. ", lines[j].strip()):
                items.append(f"<li>{inline(glue(lines[j].strip().split(' ', 1)[1]))}</li>")
                j += 1
            out.append(f'<ol start="{int(stripped.split(".")[0])}">' + "".join(items) + "</ol>")
            i = j
        elif re.match(r"#{1,3} ", stripped):
            level = len(stripped.split(" ")[0])
            out.append(f"<h{level}>{inline(glue(stripped[level + 1:]))}</h{level}>")
            i += 1
        elif stripped.startswith("^ "):
            out.append(f'<p class="label">{inline(stripped[2:])}</p>')
            i += 1
        elif re.fullmatch(r"!\[[^\]]*\]\([^)]+\)", stripped):
            alt, src = re.fullmatch(r"!\[([^\]]*)\]\(([^)]+)\)", stripped).groups()
            src = "../_shared/" + src if src.startswith(("assets/", "gravy/", "scrappy/")) else src
            out.append(f'<img class="art" src="{html.escape(src)}" alt="{html.escape(alt)}">')
            i += 1
        else:
            j = i
            para = []
            while j < len(lines) and lines[j].strip() and not re.match(r"(```|:::|\||- |\d+\. |#{1,3} |\^ |!\[)", lines[j].strip()):
                para.append(lines[j].strip())
                j += 1
            if not para:
                para, j = [stripped], i + 1
            out.append(f"<p>{inline(glue(' '.join(para)))}</p>")
            i = j
    return "".join(out)


def split_on_h3(lines):
    """Cards and QR tiles start at each `### ` (a `^ label` line may sit above it)."""
    parts, cur = [], []
    for line, code in with_fences(lines):
        starts = not code and (line.strip().startswith("^ ") or (
            line.strip().startswith("### ") and not (cur and all(not c.strip() or c.strip().startswith("^ ") for c in cur))
        ))
        if starts and any(c.strip() for c in cur):
            parts.append(cur)
            cur = []
        cur.append(line)
    if any(c.strip() for c in cur):
        parts.append(cur)
    return parts


def container(name, arg, lines):
    if name == "cards":
        return '<div class="cards">' + "".join(f'<div class="card">{blocks(p)}</div>' for p in split_on_h3(lines)) + "</div>"
    if name == "qrs":
        tiles = []
        parts = []
        for line in lines:
            if line.strip().startswith("![") or not parts:
                parts.append([])
            parts[-1].append(line)
        for part in parts:
            image = next((l for l in part if l.strip().startswith("![")), None)
            rest = [l for l in part if l is not image]
            picture = blocks([image]).replace('class="art"', "") if image else ""
            words = re.sub(r"(>[^<> ]+?/)(?=[^<> ]+</a>)", r"\1<wbr>", blocks(rest))  # long links break at the slash
            tiles.append(f'<div class="qr">{picture}<div>{words}</div></div>')
        return '<div class="qrs">' + "".join(tiles) + "</div>"
    if name == "tags":
        return '<div class="tags">' + "".join(f"<span>{inline(l.strip())}</span>" for l in lines if l.strip()) + "</div>"
    if name == "cols":
        cols, cur, depth = [], [], 0
        for line, code in with_fences(lines):
            mark = "" if code else line.strip()
            depth += 1 if mark.startswith(":::") and mark != ":::" else -1 if mark == ":::" else 0
            if mark == "+++" and depth == 0:
                cols.append(cur)
                cur = []
            else:
                cur.append(line)
        cols.append(cur)
        return '<div class="cols">' + "".join(f"<div>{blocks(c)}</div>" for c in cols) + "</div>"
    if name == "label":
        title, _, sub = arg.partition("|")
        head = f'<div class="head"><b>{inline(title.strip())}</b><span>{inline(sub.strip())}</span></div>'
        return f'<div class="label-box">{head}{blocks(lines)}</div>'
    return f'<div class="{name}">{blocks(lines)}</div>'


# Who can stand at the foot of a slide: the option, its pictures' folder, its name.
CAST = {"gravy": "Gravy the capybara", "scrappy": "Scrappy the robot"}
# Pictures in the cast's folders that show something other than the one character.
SCENES = {
    "scrappy/dance": "Gravy the capybara dancing on a laptop while Scrappy the robot covers his eyes",
    "scrappy/courier": "A blue delivery robot on four wheels",
    "gravy/cart": "Gravy the capybara pulling a cart of burger ingredients",
    "gravy/book": "Gravy the capybara asleep on an open book",
    "gravy/crumbs-plate": "A plate with the last bite of a burger and a few crumbs",
}


def steps_bar(value, meta):
    """The segmented bar of a demo: one segment a step, and one more when the
    last slide asks for feedback (`@step feedback`). It sits outside the body,
    so it stays where it is while the slides swipe past."""
    of, ends = meta["steps"], meta["feedback"]
    done = of + 1 if value == "feedback" else int(value.partition("/")[0])
    said = "Feedback" if value == "feedback" else f"Step {done} of {of}"
    bits = "".join(
        f'<i class="{"on" if n < done else ""}{" new" if n == done - 1 else ""}"{shade(n, of) if ends else ""}></i>' for n in range(of + ends))
    tail = '<span class="tail" aria-hidden="true">+ feedback</span>' if ends and value != "feedback" else ""
    return f'<p class="steps"><span class="said">{said}</span><span class="pips" aria-hidden="true">{bits}</span>{tail}</p>'


def stamped(page):
    """Puts each shared picture's fingerprint in its link. Browsers keep pictures for
    hours: without it a changed picture shows up old on a new page, in the old shape."""
    def stamp(link):
        picture = ROOT / link[1]
        return f"{link[0]}?v={hashlib.sha256(picture.read_bytes()).hexdigest()[:8]}"
    return re.sub(r"\.\./_shared/([\w./-]+)", stamp, page)


# The Reliaburger on the website's front page, from the bottom bun up.
RECIPE = ["relish", "patty", "cheddar", "bacon", "lettuce", "sauce", "pickles", "onion", "patty", "mustard", "tomato"]


# What colour a step's segment of the bar is: its ingredient's.
COLOURS = {"relish": "#8a9a2b", "patty": "#5e3b2c", "cheddar": "#f2a81d", "bacon": "#b5452f", "lettuce": "#8cc152", "sauce": "#c0392b",
           "pickles": "#6f8f2f", "onion": "#9b4f96", "mustard": "#e2b714", "tomato": "#e2452f", "lid": "#d9a55b"}


def shade(n, steps):
    """Step n's ingredient colour; the segment after the last step is the top bun."""
    return f' style="--c:{COLOURS["lid" if n >= steps else RECIPE[n % len(RECIPE)]]}"'


def tower(steps):
    """The last slide of a demo: every step becomes an ingredient, feedback the top bun."""
    def layer(kind, bit=""):
        name = kind.replace("filling ", "")
        face = f'<img class="face" src="../_shared/burger/{name}-face.webp" alt="">' if name == "patty" else ""
        tint = f' style="background:{COLOURS[name]}"' if name in COLOURS and bit else ""
        return f'<span class="layer {kind}"{bit}><img src="../_shared/burger/{name}.webp" alt="">{face}<i{tint}></i></span>'
    filling = "".join(layer(f"filling {RECIPE[n % len(RECIPE)]}", f' data-bit="{n}"') for n in range(steps))
    return (f'<div class="tower" role="img" aria-label="A Reliaburger with {steps} layers, one for every step">'
            f'{layer("base")}{filling}{layer("lid", f""" data-bit="{steps}" """.rstrip())}</div>')


def slide(chunk, number, total, meta):
    opts, body = {}, []
    for line in chunk:
        m = re.match(r"@([\w-]+)\s*(.*)", line.strip())
        if m and not any(l.strip() for l in body):
            key, value = m.groups()
            opts[key] = (opts[key] + " " + value) if key == "notes" and key in opts else value
        else:
            body.append(line)
    classes = ["slide", "L-" + opts.get("layout", "plain")]
    if "dark" in opts:
        classes.append("dark")
    steps = steps_bar(opts["step"], meta) if "step" in opts else ""
    kicker = ""
    if opts.get("kicker"):
        kicker = f'<p class="kicker">{inline(opts["kicker"])}</p>'
    gravy = ""
    who = next((name for name in CAST if name in opts), None)
    if who and meta.get("template", "capybara") != "plain":
        pose, _, says = opts[who].partition(":")
        pose = pose.strip()
        if not (ROOT / who / f"{pose}.webp").exists():
            sys.exit(f"slide {number}: no {who} pose called {pose!r} in {ROOT / who}")
        classes.append("has-gravy")
        chatter = says.strip() if meta.get("chatter") == "on" else ""
        bubble = f'<figcaption class="bubble">{inline(chatter)}</figcaption>' if chatter else ""
        gravy = (
            f'<figure class="gravy {who} {html.escape(opts.get("gravy-class", ""))}">{bubble}'
            f'<img src="../_shared/{who}/{pose}.webp" alt="{html.escape(SCENES.get(f"{who}/{pose}") or CAST[who] + ", " + pose.replace("-", " "))}">{tower(meta["steps"]) if opts.get("step") == "feedback" else ""}</figure>'
        )
    notes = f'<aside class="notes">{inline(opts["notes"])}</aside>' if opts.get("notes") else ""
    section = inline(opts.get("section", ""))
    if kicker and opts.get("layout") != "title":
        # Said once: the numbered line goes top right, in place of the section's name.
        section, kicker = inline(opts["kicker"]), ""
    return (
        f'<section class="{" ".join(classes)}" aria-label="Slide {number} of {total}">'
        f'<div class="top"><span class="wordmark"><span class="mark">r/</span>reliaburger</span>'
        f'<span class="section">{section}</span></div>'
        f'{steps}<div class="body">{kicker}{blocks(body)}{gravy}</div>'
        f'<div class="bottom"><span><button class="back" type="button">back</button><button class="full" type="button">full screen</button>'
        f'<button class="keys" type="button" aria-expanded="false" aria-controls="keys">keys</button>'
        f'<span class="foot">{inline(meta.get("footer", ""))}</span></span>'
        f'<span class="num">{number:02d} / {total:02d}</span></div>{notes}</section>'
    )


# The shortcuts, behind the "keys" button of every slide (or the ? key): closed
# until asked for. deck.js opens it and drops the F row where full screen can't work.
KEYS = (
    '<aside class="keys-panel" id="keys" aria-label="Keyboard shortcuts" hidden>'
    + "".join(
        f'<span class="k"{extra}>{"".join(f"<kbd>{k}</kbd>" for k in keys)}</span><span{extra}>{does}</span>'
        for keys, does, extra in (
            (("→", "Space"), "next", ""),
            (("←",), "back", ""),
            (("Home", "End"), "first, last", ""),
            (("N",), "notes", ""),
            (("F",), "full screen", " data-full"),
            (("?",), "these keys", ""),
        )
    )
    + "</aside>"
)


def build(deck_dir):
    source = (deck_dir / "deck.md").read_text(encoding="utf-8")
    chunks, cur = [], []
    for line, code in with_fences(source.splitlines()):
        if line.strip() == "---" and not code:
            chunks.append(cur)
            cur = []
        else:
            cur.append(line)
    chunks.append(cur)
    meta = dict(re.match(r"([\w-]+):\s*(.*)", l).groups() for l in chunks[0] if re.match(r"[\w-]+:", l))
    slides = [c for c in chunks[1:] if any(l.strip() for l in c)]
    steps = re.findall(r"^@step\s+(\S+)", source, re.M)
    meta["feedback"] = "feedback" in steps
    meta["steps"] = max((int(s.partition("/")[2]) for s in steps if "/" in s), default=0)
    body = "\n".join(slide(c, n + 1, len(slides), meta) for n, c in enumerate(slides))
    css = (ROOT / "engine" / "deck.css").read_text(encoding="utf-8")
    js = (ROOT / "engine" / "deck.js").read_text(encoding="utf-8")
    template = "plain" if meta.get("template") == "plain" else "capybara"
    page = f"""<!doctype html>
<!-- Generated by marketing/slides/build.py from deck.md: edit that file, not this one. -->
<html lang="{meta.get("lang", "en-GB")}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{html.escape(meta.get("title", "Reliaburger"))}</title>
<meta name="description" content="{html.escape(meta.get("description", ""))}">
<style>
{css}</style>
</head>
<body>
<main class="deck {template}">
{body}
{KEYS}
</main>
<div class="progress"></div>
<div class="toast" aria-hidden="true"></div>
<span class="visually-hidden" aria-live="polite"></span>
<script>
{js}</script>
</body>
</html>
"""
    target = OUT / deck_dir.name
    target.mkdir(parents=True, exist_ok=True)
    original = deck_dir / "original.pdf"
    meta["original"] = original.exists()
    if original.exists():
        # A talk already given, with its real slides: publish those, not a rebuilt page.
        shutil.copyfile(original, target / f"{deck_dir.name}.pdf")
        (target / "index.html").unlink(missing_ok=True)
    else:
        (target / "index.html").write_text(stamped(page), encoding="utf-8")
    print(f"{deck_dir.name}: {len(slides)} slides")
    meta["slug"] = deck_dir.name
    meta["slides"] = len(slides)
    return meta


MONTHS = "January February March April May June July August September October November December".split()


def long_date(iso):
    year, month, day = (int(part) for part in iso.split("-"))
    return f"{day} {MONTHS[month - 1]} {year}"


def timeline(decks):
    """docs/website/media/index.html: every deck, plus the rows of timeline.md."""
    rows = []
    for deck in decks:
        rows.append({"date": deck["date"], "kind": deck.get("kind", "talk"), "title": deck["title"],
                     "where": deck.get("event", ""), "who": deck.get("speaker", ""),
                     "youtube": deck.get("youtube", ""), "slug": deck["slug"], "slides": deck["slides"],
                     "original": deck["original"]})
    for line in (ROOT / "timeline.md").read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        cells = [c.strip() for c in line.split("|")] + [""] * 6
        rows.append({"date": cells[0], "kind": cells[1], "title": cells[2], "where": cells[3],
                     "who": cells[4], "youtube": cells[5], "slug": "", "slides": 0, "original": False})
    rows.sort(key=lambda r: (r["date"], r["kind"] == "release"), reverse=True)
    items, month = [], None
    for row in rows:
        year, m, _ = row["date"].split("-")
        if (year, m) != month:
            month = (year, m)
            items.append(f'<li class="tl-month"><h3>{MONTHS[int(m) - 1]} {year}</h3></li>')
        when = f'<time datetime="{row["date"]}">{long_date(row["date"])}</time>'
        if row["kind"] == "release":
            items.append(f'<li class="tl-release">{when}<p><strong>Reliaburger {html.escape(row["title"])}</strong> released. {inline(row["where"])}</p></li>')
            continue
        links = []
        if row["slug"]:
            base = f'../assets/media/{row["slug"]}/'
            if row["original"]:
                links.append(f'<a class="pdf-link" href="{base}{row["slug"]}.pdf">SLIDES</a>')
            else:
                links.append(f'<a class="pdf-link" href="{base}">SLIDES</a>')
            if not row["original"] and (OUT / row["slug"] / f'{row["slug"]}.pdf').exists():
                links.append(f'<a class="pdf-link" href="{base}{row["slug"]}.pdf">PDF - LAPTOP</a>')
            if not row["original"] and (OUT / row["slug"] / f'{row["slug"]}-split.pdf').exists():
                links.append(f'<a class="pdf-link" href="{base}{row["slug"]}-split.pdf">PDF - PHONE</a>')
        if row["youtube"]:
            links.append(f'<a class="pdf-link" href="{html.escape(row["youtube"])}">VIDEO</a>')
        meta = " · ".join(html.escape(x) for x in (row["where"], row["who"]) if x)
        count = f' · {row["slides"]} slides' if row["slides"] else ""
        items.append(
            f'<li class="tl-talk">{when}<div><span class="filetype">{html.escape(row["kind"].upper())}</span>'
            f'<h4>{html.escape(row["title"])}</h4><p>{meta}{count}</p>'
            f'<p class="tl-links">{" ".join(links)}</p></div></li>'
        )
    newest = long_date(rows[0]["date"])
    talks = sum(1 for r in rows if r["kind"] != "release")
    page = f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="description" content="Every Reliaburger talk and workshop, by date: slides to click through, a PDF to keep and the recording where there is one, with the releases in between.">
  <meta name="theme-color" content="#181b19">
  <title>Media: talks, workshops and slides · Reliaburger</title>
  <link rel="stylesheet" href="../style.css">
  <link rel="stylesheet" href="./media.css">
  <link rel="alternate" type="text/markdown" href="index.md">
</head>
<body>
  <a class="skip" href="#main">Skip to content</a>
  <div class="page">
    <header class="masthead">
      <a class="wordmark" href="../" aria-label="Reliaburger home"><span class="mark" aria-hidden="true">r/</span>reliaburger</a>
      <nav aria-label="Main navigation"><a href="../#install">Install</a><a href="../features">What's ready</a><a href="./">Media</a><a href="https://github.com/reliaburger/reliaburger">GitHub <span aria-hidden="true">↗</span></a></nav>
    </header>
    <!-- Generated by marketing/slides/build.py from the decks and timeline.md: edit those, not this file. -->
    <main id="main" class="media-page">
      <div class="media-intro"><div class="eyebrow">MEDIA · {talks} TALKS AND WORKSHOPS</div><h1>The world of the burger, by date.</h1><p class="lede">Every talk and workshop, newest first. Click through the slides, keep the PDF, watch the recording.</p></div>
      <section id="timeline"><h2>Timeline <a class="permalink" href="#timeline" aria-label="Link to the timeline">#</a></h2>
        <ol class="timeline">
{chr(10).join(items)}
        </ol>
      </section>
      <section id="reuse"><h2>Use them <a class="permalink" href="#reuse" aria-label="Link to using the slides">#</a></h2><p>The slides are plain web pages: a click moves forward, and a click on a command copies it. Present them, remix them, or build your own deck with <a href="https://github.com/reliaburger/reliaburger/tree/main/marketing/slides">the same generator</a>. Giving a Reliaburger talk? <a href="../feedback/">Tell us</a> and it goes on this page.</p></section>
    </main>
    <footer><span>Reliaburger · by Miko Pawlikowski</span><a href="#timeline">Media · updated {newest}</a><span class="footer-note">Static HTML and CSS, generated from marketing/slides. No tracking or third-party requests.</span></footer>
  </div>
  <script src="../assets/copy.js" defer></script>
</body>
</html>
"""
    (SITE / "media").mkdir(exist_ok=True)
    (SITE / "media" / "index.html").write_text(page, encoding="utf-8")
    shutil.copyfile(ROOT / "engine" / "media.css", SITE / "media" / "media.css")
    print(f"timeline: {len(rows)} entries")


def main():
    global OUT
    if len(sys.argv) > 1:
        # build.py <name>: build that one deck into a scratch folder, to check it parses.
        import tempfile
        OUT = pathlib.Path(tempfile.mkdtemp(prefix="slides-check-"))
        for name in sys.argv[1:]:
            build(ROOT / "decks" / name)
        print(f"checked; scratch copy in {OUT}")
        return
    for folder in ("gravy", "scrappy", "burger", "assets"):
        target = OUT / "_shared" / folder
        target.mkdir(parents=True, exist_ok=True)
        for picture in (ROOT / folder).iterdir():
            if picture.is_file():
                shutil.copyfile(picture, target / picture.name)
    decks = [build(path.parent) for path in sorted((ROOT / "decks").glob("*/deck.md"))]
    timeline(decks)


if __name__ == "__main__":
    main()
