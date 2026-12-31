#!/usr/bin/env python3
"""The files the independent checker's author gets, and nothing else (#3413).

The checker is worth something only if its author hasn't seen how
Reliaburger works, what our own checks look for or what we already know is
broken. Two pages in docs/design/torture-handover/ are all they get:

  format.md    docs/design/torture-history.md without its status header
  promises.md  docs/1.0.md's promises without the "Today" column, and its
               "What we don't promise"

Neither links anywhere, since an issue or a source file says too much.
`write` makes them from their sources, and test_torture_history.py fails when
a copy has fallen behind.

  torture_handover.py write
"""
from pathlib import Path
import re
import sys

DOCS = Path(__file__).resolve().parents[2] / "docs"
FOLDER = DOCS / "design" / "torture-handover"


def without_links(text):
    """TEXT with its links to other pages gone: a bracketed reference to an
    issue goes altogether, and any other link leaves its words."""
    text = re.sub(r"\s*\(\[#\d+\]\([^)]*\)\)", "", text)
    text = re.sub(r"\[([^\]]+)\]\((?!#)[^)]*\)", r"\1", text)
    return re.sub(r"\s*\(#\d+\)", "", text)


def page(text):
    """The format page without the header our design docs open with."""
    return without_links(re.sub(r"(?m)^\*\*(Status|Reconciled against|Sketches):\*\* .*\n", "", text)).replace(
        "\n\n\n", "\n\n")


def promises(text):
    rows = re.findall(r"(?m)^\| (\d+) \| (.+?) \| .+ \|$", text)
    if [int(number) for number, _ in rows] != list(range(1, 14)):
        raise ValueError("docs/1.0.md no longer has thirteen promises in a table of three columns")
    start = text.index("### What we don't promise")
    limits = text[start:text.index("\n## ", start)].replace("### ", "## ").strip()
    table = "\n".join(f"| {number} | {promise} |" for number, promise in rows)
    return without_links(f"# The thirteen promises\n\n| | Promise |\n|---|---|\n{table}\n\n{limits}\n")


def copies():
    """Each file handed over, and what it should hold."""
    return {FOLDER / "format.md": page((DOCS / "design" / "torture-history.md").read_text()),
            FOLDER / "promises.md": promises((DOCS / "1.0.md").read_text())}


def main(argv=None):
    if (sys.argv[1:] if argv is None else argv) != ["write"]:
        print(__doc__)
        return 2
    FOLDER.mkdir(exist_ok=True)
    for path, text in copies().items():
        path.write_text(text)
        print(path.relative_to(DOCS.parent))
    return 0


if __name__ == "__main__":
    sys.exit(main())
