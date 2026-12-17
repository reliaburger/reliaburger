# Slides

A small generator for Reliaburger talks. A deck is one text file; the result is
one web page that looks like reliaburger.com: paper, ink, one rust accent, the
`r/` mark, mono labels.

- **A click anywhere moves forward.** Arrow keys, space and Page Up/Down work
  too; `back` (bottom left), ← or a swipe right goes back.
- **A click on a command copies it**, and the slide stays where it is.
- **Things react when you point at them**: cards lift, table rows light up,
  Gravy and Scrappy never move, on hover or otherwise.
- `N` shows the speaker notes, `F` or the `full screen` button goes full screen, the address keeps the
  slide number (`#7`), and printing gives one slide a page.
- The `keys` button (bottom left) or `?` opens a small list of the shortcuts;
  it stays closed until asked for, and phones don't get it.
- **Every slide comes in two shapes**: 16:9, and a tall one for half a Mac
  screen. The page switches by itself, on the same slide, when the window
  changes. See "Two shapes".
- Held upright on a phone, a slide restacks and scrolls.

## Build

```sh
python3 marketing/slides/build.py        # every deck, and the timeline
sh marketing/slides/tools/pdf.sh         # two PDFs beside each deck (needs Chrome)
python3 marketing/slides/build.py        # again, so the timeline links the PDFs
python3 marketing/slides/tools/check_views.py --shots /tmp/shots   # before shipping
```

Python's standard library only. `decks/<name>/deck.md` becomes
`docs/website/assets/media/<name>/index.html`, the pictures in `gravy/`,
`scrappy/`, `burger/` and `assets/` are copied to `docs/website/assets/media/_shared/`, and
`docs/website/media/index.html` (reliaburger.com/media) is rewritten from the
decks' headers plus `timeline.md`. The generated files are committed: the site
has no build step. Decks sit under `assets/` because they aren't site pages (no
masthead, no Markdown copy); the timeline is one, so run `make agent-docs`
after it changes.

## Two shapes

A talk is often given with the deck on one half of the screen and a terminal or
a call on the other. So the half-screen slide is a layout of its own (bigger
type, stacked cards, one column), never the 16:9 slide shrunk.

| Window | Layout |
|---|---|
| 480px wide or less, and upright | phone: restacked, scrolls |
| anything wider, up to 1.31 times its height | half screen (also a third, and two thirds) |
| wider than that | 16:9 |

- A slide with too much on it gets smaller type, in either shape, instead of a
  cut edge. `check_views.py` fails a slide that had to go below 70%: split it.
- `?view=split` and `?view=wide` hold one shape whatever the window. The PDFs
  are printed that way: `<name>.pdf` and `<name>-split.pdf`. Cmd+P in Chrome
  always prints 16:9.
- `tools/check_views.py [--shots folder] [deck ...]` opens every slide in nine
  window sizes and a phone in headless Chrome and reports text over an edge, blocks that
  overlap, missing pictures and type too small to read. It can't judge looks:
  open the contact sheets and look at both shapes before shipping.
- At half a screen the calorie table drops its fourth column ("In plain words").

Everything but the headings is drawn 20% larger than the first decks were, so it
reads on a shared screen: one number, `--text` in `engine/deck.css` (phones stay
at 1). When a slide is too full the engine shrinks its type, which quietly takes
that 20% back, so keep slides lighter than the limits below: they were measured
before the text grew.

What fits without the type shrinking, at 1600x900 and 751x860:

| Content | 16:9 | Half screen | With Gravy (16:9 / half) |
|---|---|---|---|
| Cards | 8 | 4 | 2 / 4 |
| Table rows, 2-3 columns | 13 | 13 | fewer than 4 / 5 |
| Table rows, 4 columns | 13 | 8 | fewer than 4 / fewer than 4 |
| Listing lines | 22 | 20 | 16 / 8 |
| Commands on a step slide | 7 | 8 | 7 / 3 |
| Two-line bullets | 6 | 8 | 5 / 4 |
| Words in a paste block | 150 | 150 | 60 / 30 |
| QR codes | 4 | 3 | fewer than 2 / fewer than 2 |

Leave Gravy off wide tables and QR codes when the type size matters. Scrappy
stands beside four cards at most. `assets/burger-still.webp` has a white
background, so keep it off `@dark` slides.

## A deck

Slides are separated by a line holding only `---`. The text before the first
`---` is the deck's header:

```
title: Zero to hero with Claude: a Reliaburger workshop
description: One sentence for search engines and agents.
footer: reliaburger.com · Zero to hero with Claude
date: 2026-12-14
kind: workshop            (workshop, keynote or talk)
event: LLMday Montevideo
speaker: Mark Pawlikowski
youtube: https://youtu.be/...
```

`date`, `kind`, `event`, `speaker` and `youtube` feed the timeline.

A talk already given keeps its real slides: put their PDF in the deck's folder
as `original.pdf` and the site publishes that instead of a rebuilt page (the
`deck.md` stays for the timeline and as the talk's text).

Two more header lines choose the look. `template: plain` is for talks already
given: the slides as they were, no Gravy and nothing animating in. Without it
a deck uses the capybara template. Gravy's lines (`@gravy pose: line`) stay
hidden unless the header says `chatter: on`.

A slide starts with its options, one per line, then its content:

| Option | What it does |
|---|---|
| `@layout title` | `title`, `plain` (the default), `statement`, `scene`, `panorama`, `calories`, `step`, `outro` |
| `@section Hands on` | The label top right |
| `@kicker 01 / What it is` | The small rust line above the heading |
| `@step 3/11` | Instead of a kicker: "Step 3 of 11" and a segmented bar across the slide. The bar stands still; only the newest segment fills |
| `@step feedback` | The last slide, with `@gravy`: the bar's last segment is the feedback. The segments then ride to the plate and become a burger, one ingredient per step (`RECIPE` in `build.py`, the order of the burger on the front page), the feedback as the top lettuce. Use `@scrappy plate` with `@gravy-class plate`: an arm holds the plate in from off the screen. The codes in `:::qrs` get large there, so people can scan them from their seats |
| `@dark` | Ink background |
| `@gravy peek: Say "this computer".` | Gravy in that pose, with a speech bubble (the text is optional) |
| `@scrappy serve: Order up.` | Scrappy the robot instead, same rules |
| `@gravy-class small` | `small`, `wide` (for the lying-down poses) or `left` |
| `@notes ...` | Speaker notes; several `@notes` lines are joined |

Content is a small Markdown:

- `# `, `## `, `### ` headings; paragraphs; `- ` and `1. ` lists (one level); `**bold**`, `*italic*`,
  `` `code` `` and `[links](https://...)`.
- A ` ```sh ` block is a terminal: every line is its own copy button, a line
  starting with `#` is a comment, and a line ending in `\` joins the next. Text
  after `sh` is the panel's title.
- A ` ```paste Title ` block is one big button that copies the whole text, for
  a prompt to paste into Claude.
- A ` ```code Title ` block is a listing (TOML, C, anything that isn't a
  command): kept as written, small, one button copies all of it.
- A `|` table. Start a row's first cell with `=` for the total row.
- `![alt](assets/picture.webp)` for a picture in `assets/`.
- Containers, closed by a line holding only `:::`:
  - `:::cards` – a card starts at each `### ` (a `^ LABEL` line above it is its
    small label)
  - `:::cols` – columns, separated by a line holding `+++`
  - `:::tags` – one outlined tag per line
  - `:::note` – a paragraph with the accent rule
  - `:::label Title | sub` – the nutrition-label frame around a table
  - `:::zero` – a side panel; if it opens with a short paragraph (`0 g`), that
    is drawn big
  - `:::qrs` – QR tiles: each starts at its `![](...)` line

Layouts: `title` puts the picture on the right; `statement` is one big line;
`panorama` is one headline over a scene as wide as the slide: give it two
pictures, the wide one first and a tall one for half a screen and phones.
`scene` is a whole drawn scene beside the words, or under them on half a screen;
`step` is a demo step (heading, commands, then what they do in plain words and
a "Look for:" list); `calories` is the two-column comparison; `outro` is the
QR page.

House rules for a deck: few words, one idea a slide, every command explained
in plain words next to it, numbers only with a source in the notes.

## Text rules

- A deck is proofread slide by slide before it ships: spelling, grammar, facts,
  and how every line breaks, in both shapes.
- No word alone on the last line, no line that ends on the first word of a
  sentence, nothing left hanging after a colon; the lines of a block are of
  similar length. The engine balances lines (`text-wrap: balance`) and ties
  stranded words to their neighbour (`glue` in `build.py`), and
  `tools/check_views.py` fails a slide that still has one. Reword a flagged
  line rather than forcing a break.
- A deck that is reused says nothing that belongs to one past event: no "the
  demo from <conference>", no speaker of an earlier edition. The deck's own
  header (title, footer, event) is the only place an event is named.
- PDFs carry no soft shadows and no pieces that exist only for an animation:
  phones and Preview draw the first as grey boxes and show the second.

## Gravy

Slides swipe: left going forward, right going back, the heading first and the
character last. Logo, bar and page number always hold still. When one of the two
slides is dark the whole sheet moves behind them, and they change colour as its edge
goes by. On the last slide the bar is a belt: the segments slide along their own line until
they are above the plate, turn into ingredients there and drop straight down (the patties flip once). With reduced motion, in print and after a
resize nothing moves, and the burger just stands there. The burger's pieces are in
`burger/` (the two buns `base` and `lid`, one picture per ingredient, and `patty-face`
seen from above), stacked by `.tower` in
`engine/deck.css`.

The fleet scene (`assets/fleet-wide.webp`, `assets/fleet-tall.webp`) is a collage:
every ship, creature and sailor is its own cut-out in `fleet/`, and
`python3 tools/fleet_scene.py` puts them together. To move a piece, change its line
there and run it again. The pieces stand in rows on the plain page, each with its
own shadow: no sea behind them and nothing pasted onto the ship (that looked
like floating figures). No product logos in it, only sea creatures.

The full-size originals of drawn pictures are in `originals/`. They are not copied to
the site: start from them when a picture is needed bigger or elsewhere.

Picture links carry a fingerprint (`build.webp?v=1a2b3c4d`), so a redrawn picture
shows at once instead of when the visitor's browser forgets the old one.

Poses in `gravy/`: `asleep`, `back`, `bath`, `burger`, `captain` (the
Kubernetes captain laughing with Gravy in his arms; an anchor on the hat, never the
Kubernetes logo; with `@gravy-class captain`), `crates`, `crumbs`,
`lantern`, `laptop`, `lettuce` and `yawn` are drawn one at a time at full size.
`box`, `curious`, `look-up`, `nudge`, `peek`, `side-eye`, `sniff` and `walk` are
older, cut from two sheets (`gravy/sheets/`), and go soft at today's size:
redraw one before using it. All come from the explainer's character sheet
(`marketing/explainer/characters/gravy 1.png`).

Use characters sparingly, on about two slides in three at most, and leave them
off the fullest slides. The pose has to say something about its slide (the
laptop and the burger on "You, Claude and a burger"), not just stand there.

Gravy stays in character (see the explainer's bible): very still, perfectly
content, no costume, no tricks. In a deck it comments on the boring commands;
it never explains them.

To add a pose: generate it alone, at 2K, from the character sheet on a plain
backdrop, remove the background, trim the empty edges, save it as a webp about
1000px tall, and look at its edge on a dark slide and a light one.
(`tools/cut_gravy.py` cut the old sheets.)

## Scrappy

The explainer's robot, at work: `flip` (patties on the grill, for a title
slide), `build` (putting the burger together), `hello`, `serve`, `inspect`,
`ask`, `diva` (cannot bear to look, covers its eyes), `plate` (only an arm, holding a
plate; the last slide). When it cooks (`flip`, `build`) it wears a chef's hat. One figure a slide: Gravy or Scrappy, not both. A title picture is
`![Scrappy ...](scrappy/flip.webp)`.

Scrappy has four arms, one wheel and a screen for a face; never menacing, sleek
or branded. It faces left, towards the words. To add a pose, generate it one at
a time (sheets of several came out with doubled heads) from
`marketing/explainer/characters/` and an existing pose, remove the background,
trim the empty edges, save it as a webp here, and count the arms.

## QR codes

`swift tools/qr.swift <url> assets/qr-<name>.png` makes one with macOS's own
generator and reads it back, so a code that doesn't scan never ships.
