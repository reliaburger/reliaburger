#!/usr/bin/env python3
"""The staged install's UI checks (soak-coverage chunk H2): what a terminal
showed, and whether `relish agent source` describes the candidate.

    staged_ui.py screen RAW                  the text a pseudo-terminal capture shows
    staged_ui.py missing SCREEN NODES WORD.. the words and node names SCREEN lacks
    staged_ui.py source VERSION GREP CANDIDATE
                                             PASS or FAIL: DETAIL for the source checks

NODES is `relish nodes -o json`; VERSION and GREP are `relish agent source
version -o json` and `grep -o json`; CANDIDATE is the release's candidate.json.
"""

import json
import re
import sys
from pathlib import Path

# Escape sequences a full-screen program writes: CSI (cursor moves, colours,
# modes), OSC (titles) and the two-byte charset and keypad switches. Each
# becomes a space, so text the cursor moved apart doesn't run together.
ESCAPES = re.compile(
    rb"\x1b\[[0-9;?<>=]*[ -/]*[@-~]"
    rb"|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"
    rb"|\x1b[()][A-Za-z0-9]"
    rb"|\x1b[=>78DEHM]"
)

# A file the grep must find, so the answer comes from this binary's own source.
GREP_FILE = "src/relish/dashboard.rs"


# A cursor move to ROW;COL (CSI H or f; both default to 1).
CURSOR = re.compile(r"\x1b\[(\d*)(?:;(\d*))?[Hf]")
# Any other escape, for the grid: it changes no cell.
OTHER = re.compile(
    r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[()][A-Za-z0-9]|\x1b[=>78DEHM]"
)


def grid_rows(raw: bytes) -> list[str]:
    """Every row a cursor-addressed terminal showed, frame after frame.

    A full-screen program like ratatui redraws only the cells that changed,
    moving the cursor between them, so a name on screen may be written in
    pieces across frames (#2921). Replaying the moves onto a grid gives the
    rows as a person saw them; a row is kept each time the cursor moves."""
    text = raw.decode("utf-8", "replace")
    cells: dict[tuple[int, int], str] = {}
    row = col = 0
    seen: dict[str, None] = {}

    def snapshot() -> None:
        width = max((c for _, c in cells), default=-1) + 1
        for r in sorted({r for r, _ in cells}):
            line = "".join(cells.get((r, c), " ") for c in range(width)).rstrip()
            if line.strip():
                seen.setdefault(line, None)

    i = 0
    while i < len(text):
        char = text[i]
        if char == "\x1b":
            move = CURSOR.match(text, i)
            if move:
                snapshot()
                row = int(move.group(1) or 1) - 1
                col = int(move.group(2) or 1) - 1
                i = move.end()
                continue
            other = OTHER.match(text, i)
            if other:
                if other.group().endswith(("2J", "?1049l")):
                    snapshot()
                    cells.clear()
                i = other.end()
                continue
            i += 1
            continue
        if char == "\r":
            col = 0
        elif char == "\n":
            row += 1
        elif char >= " " and char != "\x7f":
            cells[(row, col)] = char
            col += 1
        i += 1
    snapshot()
    return list(seen)


def screen(raw: bytes) -> str:
    """The text a capture shows: the bytes with escapes and control bytes as
    spaces, then each row the screen showed, so text a redraw wrote in
    pieces still reads whole."""
    text = ESCAPES.sub(b" ", raw).decode("utf-8", "replace")
    flat = re.sub(r"[\x00-\x08\x0b-\x1f\x7f]", " ", text)
    return flat + "\n" + "\n".join(grid_rows(raw)) + "\n"


def node_names(nodes: list) -> list[str]:
    """Every node `relish nodes -o json` lists."""
    return [node["node_id"] for node in nodes]


def missing(text: str, nodes: list, words: list[str]) -> list[str]:
    """The words and node names that never appear on the screen."""
    return [word for word in [*words, *node_names(nodes)] if word not in text]


def source_verdict(version: dict, grep: dict, candidate: dict) -> tuple[bool, str]:
    """Whether the source inside the binary is the candidate's, and searchable."""
    if not version.get("ok") or not grep.get("ok"):
        return False, "relish agent source answered ok: false"
    data = version["data"]
    if data.get("commit") != candidate["commit"]:
        return False, f"commit {data.get('commit')} is not the candidate's {candidate['commit']}"
    if data.get("digest") != candidate["source_digest"]:
        return False, f"source digest {data.get('digest')} is not the candidate's {candidate['source_digest']}"
    if data.get("dirty"):
        return False, "the source is from a dirty tree"
    cluster = data.get("cluster") or {}
    behind = [node.get("node") for node in cluster.get("nodes", []) if not node.get("matches")]
    if cluster.get("state") != "checked" or not cluster.get("nodes") or behind:
        return False, f"nodes not on this source: {behind or cluster.get('state')}"
    files = {match.get("path") for match in grep["data"].get("matches", [])}
    if GREP_FILE not in files:
        return False, f"grep found nothing in {GREP_FILE}"
    nodes = len(cluster["nodes"])
    return True, f"commit {candidate['commit'][:12]}, {data.get('files')} files, {nodes} nodes match"


def main(argv: list[str]) -> int:
    if len(argv) >= 2 and argv[0] == "screen":
        sys.stdout.write(screen(Path(argv[1]).read_bytes()))
        return 0
    if len(argv) >= 3 and argv[0] == "missing":
        text = Path(argv[1]).read_text()
        nodes = json.loads(Path(argv[2]).read_text())
        print(" ".join(missing(text, nodes, argv[3:])))
        return 0
    if len(argv) == 4 and argv[0] == "source":
        try:
            version, grep, candidate = (json.loads(Path(path).read_text()) for path in argv[1:])
            ok, detail = source_verdict(version, grep, candidate)
        except (OSError, ValueError, KeyError, TypeError) as error:
            ok, detail = False, f"unreadable answer: {error}"
        print(f"{'PASS' if ok else 'FAIL'}: {detail}")
        return 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
