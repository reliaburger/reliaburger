#!/usr/bin/env python3
"""Helpers for the clean-machine restore lane, qualify-clean-restore.sh.

    clean_restore.py tree-script
        the POSIX shell (BusyBox is enough) that lists a directory tree, one
        line per entry: path, raw mode, owner, group, size, links, inode,
        blocks, modification time, and a file's SHA-256 or a link's target.
        Run it inside the app's container with the volume's mount path
    clean_restore.py tree-compare BEFORE AFTER
        two listings: exits 1 naming every difference, 0 when the restored
        tree is the one archived, byte for byte
    clean_restore.py tree-digest LISTING
        `DIGEST ENTRIES` of a listing, the same for two trees exactly when
        tree-compare finds them identical. late.txt is left out
    clean_restore.py app-entries APPS_JSON
        `relish apps -o json` as the torture history's `apps` list
    clean_restore.py newest LISTING_JSON VOLUME
        `relish snapshot list APP --from URL -o json`: prints
        `EPOCH MANIFEST NODE BYTES` for the newest readable archive of
        VOLUME, or exits 1
    clean_restore.py phases POLL_LOG APP
        lines of `EPOCH_MS<TAB>relish move status -o json`: prints a JSON
        object with the newest restore of APP, the first time each phase was
        seen, and its failure if it had one
    clean_restore.py node-toml TEMPLATE OUT --name N --address A --peers A,B,C [--join A]
        a replacement machine's node.toml from the old one's: its name,
        address, DNS listener, bootstrap peers and join seed changed,
        everything else kept
    clean_restore.py untrusted-text JSON_FILE KEY
        the text of an `untrusted` field (or a plain string) at KEY

Stdlib only, Python 3.11 or later.
"""
import argparse
import datetime
import hashlib
import json
from pathlib import Path
import sys
import tomllib

HERE = Path(__file__).resolve().parent

# The listing runs in the container, so it sticks to what BusyBox has.
# `%f` is the raw mode in hex: the file type and the permission bits,
# setuid, setgid and sticky included. A volume on a loop-mounted ext4 has a
# `lost+found` the archive never held, so the listing leaves it out.
TREE_SCRIPT = r"""set -eu
cd "$1"
find . ! -path ./lost+found ! -path './lost+found/*' | LC_ALL=C sort | while IFS= read -r path; do
    facts=$(stat -c '%f %u %g %s %h %i %b %Y' "$path")
    if [ -L "$path" ]; then
        extra="link:$(readlink "$path")"
    elif [ -f "$path" ]; then
        extra="sha256:$(sha256sum "$path" | cut -d' ' -f1)"
    else
        extra=-
    fi
    printf '%s\t%s\t%s\n' "$path" "$facts" "$extra"
done
"""

S_IFMT = 0o170000
S_IFDIR = 0o040000
S_IFREG = 0o100000
S_IFLNK = 0o120000


def parse_tree(text):
    """A listing as {path: facts}. Refuses a line it can't read."""
    entries = {}
    for number, line in enumerate(text.splitlines(), 1):
        if not line.strip():
            continue
        parts = line.split("\t")
        if len(parts) != 3:
            raise ValueError(f"line {number}: expected path, facts and extra: {line!r}")
        path, facts, extra = parts
        fields = facts.split()
        if len(fields) != 8:
            raise ValueError(f"line {number}: expected eight stat fields: {facts!r}")
        raw, uid, gid, size, links, inode, blocks, mtime = fields
        if path in entries:
            raise ValueError(f"line {number}: {path} listed twice")
        entries[path] = {
            "mode": int(raw, 16),
            "uid": int(uid),
            "gid": int(gid),
            "size": int(size),
            "links": int(links),
            "inode": int(inode),
            "blocks": int(blocks),
            "mtime": int(mtime),
            "extra": extra,
        }
    if "." not in entries:
        raise ValueError("the listing has no root entry (.)")
    return entries


def kind(entry):
    return {S_IFDIR: "directory", S_IFREG: "file", S_IFLNK: "symlink"}.get(
        entry["mode"] & S_IFMT, f"type {entry['mode'] & S_IFMT:o}")


def sparse(entry):
    """Whether a file holds fewer bytes on disk than its length."""
    return entry["blocks"] * 512 < entry["size"]


def hardlink_groups(entries):
    """The sets of paths that name one file, for files with more than one name."""
    groups = {}
    for path, entry in entries.items():
        if kind(entry) == "file" and entry["links"] > 1:
            groups.setdefault(entry["inode"], set()).add(path)
    return {frozenset(paths) for paths in groups.values()}


def compare_trees(before, after):
    """Every way the restored tree differs from the archived one.

    Compared: the same paths; each entry's type, permission bits, owner and
    group; a file's length, contents, link count and whether it's sparse; a
    symlink's target; modification times of files and directories (not of
    the root, which the restore makes, nor of symlinks); and which paths are
    hardlinks of one another. Not compared: inode numbers, a directory's
    length and a file's exact block count, which belong to the filesystem.
    """
    problems = []
    for path in sorted(before.keys() - after.keys()):
        problems.append(f"{path}: missing after the restore")
    for path in sorted(after.keys() - before.keys()):
        problems.append(f"{path}: not in the archived tree")
    for path in sorted(before.keys() & after.keys()):
        old, new = before[path], after[path]
        if kind(old) != kind(new):
            problems.append(f"{path}: was a {kind(old)}, is a {kind(new)}")
            continue
        if old["mode"] & 0o7777 != new["mode"] & 0o7777:
            problems.append(f"{path}: mode {old['mode'] & 0o7777:04o} became {new['mode'] & 0o7777:04o}")
        for field in ("uid", "gid"):
            if old[field] != new[field]:
                problems.append(f"{path}: {field} {old[field]} became {new[field]}")
        if old["extra"] != new["extra"]:
            problems.append(f"{path}: {old['extra']} became {new['extra']}")
        if kind(old) == "file":
            if old["size"] != new["size"]:
                problems.append(f"{path}: {old['size']} bytes became {new['size']}")
            if old["links"] != new["links"]:
                problems.append(f"{path}: {old['links']} links became {new['links']}")
            if sparse(old) != sparse(new):
                problems.append(f"{path}: {'sparse' if sparse(old) else 'dense'} became "
                                f"{'sparse' if sparse(new) else 'dense'}")
        if path != "." and kind(old) != "symlink" and old["mtime"] != new["mtime"]:
            problems.append(f"{path}: modified {old['mtime']} became {new['mtime']}")
    old_groups, new_groups = hardlink_groups(before), hardlink_groups(after)
    for group in sorted(old_groups - new_groups, key=sorted):
        problems.append(f"hardlinks {', '.join(sorted(group))}: no longer one file")
    for group in sorted(new_groups - old_groups, key=sorted):
        problems.append(f"hardlinks {', '.join(sorted(group))}: one file only after the restore")
    return problems


def tree_digest(entries, without=("./late.txt",)):
    """A hash of everything compare_trees compares, and nothing else."""
    entries = {path: entry for path, entry in entries.items() if path not in without}
    facts = []
    for path in sorted(entries):
        entry = entries[path]
        fact = [path, kind(entry), entry["mode"] & 0o7777, entry["uid"], entry["gid"], entry["extra"]]
        if kind(entry) == "file":
            fact += [entry["size"], entry["links"], sparse(entry)]
        if path != "." and kind(entry) != "symlink":
            fact.append(entry["mtime"])
        facts.append(fact)
    groups = sorted(sorted(group) for group in hardlink_groups(entries))
    return hashlib.sha256(json.dumps([facts, groups]).encode()).hexdigest()[:16], len(entries)


def app_entries(listing):
    """`relish apps -o json` in the words of docs/design/torture-history.md."""
    return [{"namespace": row["namespace"], "app": row["app"], "wanted": row["desired"]} for row in rows_of(listing)]


def text_of(value):
    """The text of a plain string or of an `untrusted` wrapper."""
    if isinstance(value, dict) and "untrusted" in value:
        return "\n".join(value["untrusted"].get("lines", []))
    if value is None:
        return None
    return str(value)


def rows_of(listing):
    """The rows of a `-o json` answer, with or without an `ok`/`data` envelope."""
    if isinstance(listing, dict) and "data" in listing:
        listing = listing["data"]
    if not isinstance(listing, list):
        raise ValueError("expected a list of archives")
    return listing


def rfc3339_epoch(text):
    return int(datetime.datetime.fromisoformat(text.replace("Z", "+00:00")).timestamp())


def newest_archive(listing, volume):
    """The newest readable archive of VOLUME: (epoch, manifest, node, bytes)."""
    best = None
    for row in rows_of(listing):
        if row.get("error") or not row.get("created_at"):
            continue
        if text_of(row.get("volume_path")) != volume:
            continue
        candidate = (rfc3339_epoch(row["created_at"]), text_of(row["manifest"]),
                     text_of(row.get("node")), int(row.get("archive_bytes") or 0))
        if best is None or candidate[0] > best[0]:
            best = candidate
    return best


def restore_phases(poll_lines, app):
    """The newest restore of APP in a poll log, and when each phase was first seen."""
    found = None
    for line in poll_lines:
        if not line.strip():
            continue
        stamp, _, body = line.partition("\t")
        try:
            listing = json.loads(body)
        except json.JSONDecodeError:
            continue
        if isinstance(listing, dict) and "data" in listing:
            listing = listing["data"]
        moves = listing.get("moves", []) if isinstance(listing, dict) else []
        for record in moves:
            if record.get("restore") is None or record["replica"]["app"]["name"] != app:
                continue
            if found is None or record["requested_at_unix_ms"] > found["requested_at_unix_ms"]:
                found = {"id": record["id"], "requested_at_unix_ms": record["requested_at_unix_ms"],
                         "target": record["target"], "seen": {}}
            if record["id"] != found["id"]:
                continue
            found["seen"].setdefault(record["phase"], int(stamp))
            found["phase"] = record["phase"]
            found["changed_at_unix_ms"] = record["changed_at_unix_ms"]
            found["failure"] = record["restore"].get("failure")
            found["home_off"] = record["restore"].get("home_off")
    return found


def load_toml_set():
    if str(HERE) not in sys.path:
        sys.path.insert(0, str(HERE))
    import sustained_check
    return sustained_check.toml_set


def replacement_node_toml(template, name, address, peers, join=None):
    """A new machine's node.toml from the one it replaces."""
    toml_set = load_toml_set()
    assignments = [
        ("node.name", json.dumps(name)),
        ("network.advertise_address", json.dumps(address)),
        ("dns.listen", json.dumps(f"{address}:53")),
        ("security.bootstrap_peers", json.dumps(list(peers))),
        ("cluster.join", json.dumps([f"{join}:9443"] if join else [])),
    ]
    text = toml_set(template, assignments)
    parsed = tomllib.loads(text)
    if parsed["node"]["name"] != name or parsed["network"]["advertise_address"] != address:
        raise ValueError("the new node.toml doesn't say what was set")
    return text


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("tree-script")
    compare = commands.add_parser("tree-compare")
    compare.add_argument("before")
    compare.add_argument("after")
    digest = commands.add_parser("tree-digest")
    digest.add_argument("listing")
    apps = commands.add_parser("app-entries")
    apps.add_argument("apps_json")
    newest = commands.add_parser("newest")
    newest.add_argument("listing")
    newest.add_argument("volume")
    phases = commands.add_parser("phases")
    phases.add_argument("log")
    phases.add_argument("app")
    node = commands.add_parser("node-toml")
    node.add_argument("template")
    node.add_argument("out")
    node.add_argument("--name", required=True)
    node.add_argument("--address", required=True)
    node.add_argument("--peers", required=True)
    node.add_argument("--join")
    untrusted = commands.add_parser("untrusted-text")
    untrusted.add_argument("json_file")
    untrusted.add_argument("key")
    args = parser.parse_args(argv)

    if args.command == "tree-script":
        sys.stdout.write(TREE_SCRIPT)
        return 0
    if args.command == "tree-compare":
        before = parse_tree(Path(args.before).read_text())
        after = parse_tree(Path(args.after).read_text())
        problems = compare_trees(before, after)
        for problem in problems:
            print(problem)
        if problems:
            return 1
        files = sum(1 for entry in before.values() if kind(entry) == "file")
        size = sum(entry["size"] for entry in before.values() if kind(entry) == "file")
        print(f"identical: {len(before)} entries, {files} files, {size} bytes")
        return 0
    if args.command == "tree-digest":
        print(*tree_digest(parse_tree(Path(args.listing).read_text())))
        return 0
    if args.command == "app-entries":
        print(json.dumps(app_entries(json.loads(Path(args.apps_json).read_text()))))
        return 0
    if args.command == "newest":
        found = newest_archive(json.loads(Path(args.listing).read_text()), args.volume)
        if found is None:
            print(f"no readable archive of {args.volume}", file=sys.stderr)
            return 1
        print(*found)
        return 0
    if args.command == "phases":
        found = restore_phases(Path(args.log).read_text().splitlines(), args.app)
        if found is None:
            print(f"no restore of {args.app} in {args.log}", file=sys.stderr)
            return 1
        print(json.dumps(found, sort_keys=True))
        return 0
    if args.command == "node-toml":
        text = replacement_node_toml(Path(args.template).read_text(), args.name, args.address,
                                     [peer for peer in args.peers.split(",") if peer], args.join)
        Path(args.out).write_text(text)
        return 0
    if args.command == "untrusted-text":
        value = json.loads(Path(args.json_file).read_text())
        for key in args.key.split("."):
            value = value[int(key)] if isinstance(value, list) else value[key]
        print(text_of(value))
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
