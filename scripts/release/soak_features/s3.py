"""The s3 feature's checks (the soak coverage plan's chunk N, #2646):
Parquet export to object storage, and SQL search over the bucket.

The harness side is sustained/features/s3.sh. It runs a SeaweedFS S3
server (`weed mini`, the pinned build `make test-s3` uses) on the Mac, under
soak_host_service.py, with one bucket, soak-export. Node 1 exports its logs
there (`[logs] export_path = "s3://soak-export/logs"`, its Bun given the
server's address and keys through a systemd drop-in) instead of to the
directory the core soak checks, and the core leaves node 1's logs to this
feature. Each check lists node 1's log store and the bucket:

  s3-export.txt     `src logs NAME SHA` for each Parquet file in node 1's
                    store and `dest logs NODE/SHA-NAME DIGEST|verified` for
                    each object in the bucket, the core's own export format,
                    so sustained_check.export_findings judges it: a file that
                    leaves the store must be in the bucket, byte for byte
  s3-server.json    whether the S3 server was running
  s3-actions.jsonl  each cycle's `relish logs-search` over the bucket, run
                    from the Mac: its outcome and the rows it counted

Run as a script, it's the harness's helper: `inventory` lists the bucket and
hashes the objects it hasn't verified yet.
"""
import argparse
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path
import xml.etree.ElementTree as ElementTree

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import sustained_check  # noqa: E402

# Every check here is new in 0.4.1's gate (question 11 of the 0.4.1 plan).
PROBATION = True

BUCKET = "soak-export"
PREFIX = "logs/"
NODE_KEY = "s3"
SEARCHES_KEPT = 40
S3_NAMESPACE = "{http://s3.amazonaws.com/doc/2006-03-01/}"
# NODE/SHA256-NAME.parquet under the prefix: what Bun's export writes.
ARCHIVE_KEY = re.compile(r"[^/]+/[0-9a-f]{64}-[^/]+\.parquet")


def need(metadata):
    return 4 if metadata.get("tier") == "final" else 1


def required(metadata):
    return {"feature:s3:search": need(metadata)}


# --- the bucket ---------------------------------------------------------------------

def parse_listing(text):
    """([(key, size), ...], continuation token or None) from a ListObjectsV2 answer."""
    try:
        root = ElementTree.fromstring(text)
    except ElementTree.ParseError as error:
        raise ValueError(f"the listing isn't XML: {error}") from None
    if root.tag != S3_NAMESPACE + "ListBucketResult":
        raise ValueError(f"not a bucket listing: {text[:200]!r}")
    keys = [(item.findtext(S3_NAMESPACE + "Key"), int(item.findtext(S3_NAMESPACE + "Size") or 0))
            for item in root.findall(S3_NAMESPACE + "Contents")]
    truncated = root.findtext(S3_NAMESPACE + "IsTruncated") == "true"
    return keys, (root.findtext(S3_NAMESPACE + "NextContinuationToken") if truncated else None)


def inventory(keys, verified, fetch, prefix=PREFIX):
    """The `dest` lines for KEYS, and the keys newly verified.

    A key in VERIFIED was hashed before and matched its name; any other is
    read with FETCH (key -> hex SHA-256) and verified when its name's digest
    matches."""
    lines, newly = [], set()
    for key in keys:
        if not key.startswith(prefix):
            continue
        name = key[len(prefix):]
        if not ARCHIVE_KEY.fullmatch(name):
            continue
        if key in verified:
            lines.append(f"dest logs {name} verified")
            continue
        actual = fetch(key)
        lines.append(f"dest logs {name} {actual}")
        if name.rsplit("/", 1)[-1].startswith(actual + "-"):
            newly.add(key)
    return lines, newly


def curl(endpoint, credentials, path, query=None):
    """GET ENDPOINT/PATH signed with the server's keys; a running curl whose
    stdout is the body. The keys go to curl on its stdin, not its arguments."""
    key, secret = credentials
    url = f"{endpoint}/{path}"
    if query:
        url += "?" + "&".join(f"{name}={value}" for name, value in query)
    config = f'user = "{key}:{secret}"\n'
    process = subprocess.Popen(["curl", "-fsS", "--max-time", "120", "--aws-sigv4", "aws:amz:us-east-1:s3",
                                "--config", "-", url], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE)
    process.stdin.write(config.encode())
    process.stdin.close()
    return process


def list_keys(endpoint, credentials, bucket, prefix):
    import urllib.parse
    keys, token = [], None
    while True:
        query = [("list-type", "2"), ("prefix", urllib.parse.quote(prefix, safe=""))]
        if token:
            query.append(("continuation-token", urllib.parse.quote(token, safe="")))
        process = curl(endpoint, credentials, bucket, query)
        body, error = process.communicate(timeout=180)
        if process.returncode != 0:
            raise RuntimeError(f"listing {bucket}/{prefix} failed: {error.decode(errors='replace').strip()}")
        page, token = parse_listing(body.decode())
        keys += [key for key, _ in page]
        if not token:
            return keys


def fetch_digest(endpoint, credentials, bucket, key):
    process = curl(endpoint, credentials, f"{bucket}/{key}")
    digest = hashlib.sha256()
    for chunk in iter(lambda: process.stdout.read(1 << 20), b""):
        digest.update(chunk)
    error = process.stderr.read()
    if process.wait(timeout=180) != 0:
        raise RuntimeError(f"reading {key} failed: {error.decode(errors='replace').strip()}")
    return digest.hexdigest()


def search_rows(text):
    """The count `relish logs-search ... "SELECT count(*) AS n ..."` printed, or None."""
    for line in (text or "").splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict) and isinstance(row.get("n"), int):
            return row["n"]
    return None


# --- findings -------------------------------------------------------------------------

def json_lines(snapshot, name):
    rows = []
    for line in (sustained_check.read(snapshot, name) or "").splitlines():
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict):
            rows.append(value)
    return rows


def findings(state, snapshot, now, fault_window):
    found = []
    server = sustained_check.read_json(snapshot, "s3-server.json")
    if server is not None and not server.get("alive"):
        stopped = server.get("stopped") or {}
        parent = stopped.get("parent")
        if parent is not None and server.get("harness") is not None and parent != server.get("harness"):
            found.append(sustained_check.finding("s3-server", "warn",
                                                 "the S3 server stopped with an earlier harness process; restarted",
                                                 "weed"))
        else:
            reason = stopped.get("reason") or "no reason recorded"
            found.append(sustained_check.finding("s3-server", "fail",
                                                 f"the S3 server wasn't running ({reason}); restarted (see s3/log)",
                                                 "weed"))
    text = sustained_check.read(snapshot, "s3-export.txt")
    if text is not None:
        export = sustained_check.export_findings(state, NODE_KEY, text)
        for item in export:
            key = {"export-lost": "lost", "export-corrupt": "corrupt"}.get(item["check"])
            if key:
                state[key] = state.get(key, 0) + 1
        found += [dict(item, target="node 1 to s3://soak-export") for item in export]
        destination = (state.get("export_counts") or {}).get(NODE_KEY, {}).get("destination", 0)
        state["objects"] = max(state.get("objects", 0), destination)
    for action in json_lines(snapshot, "s3-actions.jsonl"):
        searches = state.setdefault("searches", [])
        if action.get("kind") != "search" or any(known.get("id") == action.get("id") for known in searches):
            continue
        clean = action.get("outcome") == "ok"
        searches.append(dict(id=action.get("id"), clean=clean, rows=action.get("rows")))
        del searches[:-SEARCHES_KEPT]
        if not clean:
            found.append(sustained_check.finding("s3-search", "fail",
                                                 f"relish logs-search over s3://{BUCKET}/{PREFIX}… "
                                                 f"({action.get('id')}): {action.get('detail') or 'failed'}",
                                                 "relish logs-search"))
    return found


# --- the record ---------------------------------------------------------------------

def gates(state, metadata, elapsed):
    objects, lost, corrupt = state.get("objects", 0), state.get("lost", 0), state.get("corrupt", 0)
    searches = state.get("searches", [])
    clean = [search for search in searches if search.get("clean")]
    last = clean[-1].get("rows") if clean else None
    count = need(metadata)
    return [
        dict(feature="Parquet export and SQL search",
             check="every Parquet file leaving node 1's store is in the bucket, byte for byte",
             observed=f"{objects} objects, {lost} lost, {corrupt} corrupt",
             required="≥ 1 object, 0 lost, 0 corrupt",
             verdict="PASS" if objects >= 1 and not lost and not corrupt else "FAIL"),
        dict(feature="Parquet export and SQL search", check="relish logs-search over the bucket answers",
             observed=f"{len(clean)} of {len(searches)} searches answered"
                      + (f", the last with {last} log lines" if last is not None else ""),
             required=f"≥ {count}, every one",
             verdict="PASS" if len(clean) >= count and len(clean) == len(searches) else "FAIL"),
    ]


# --- command line -----------------------------------------------------------------------

def main(argv=None):
    parser = argparse.ArgumentParser(description="the s3 soak feature's helper")
    commands = parser.add_subparsers(dest="command", required=True)
    take = commands.add_parser("inventory", help="list the bucket and append the dest lines to --out")
    take.add_argument("--endpoint", required=True)
    take.add_argument("--credentials", required=True, help="a file: the key on line 1, the secret on line 2")
    take.add_argument("--bucket", default=BUCKET)
    take.add_argument("--prefix", default=PREFIX)
    take.add_argument("--verified", required=True, help="the keys verified before, one a line; extended")
    take.add_argument("--out", required=True)
    count = commands.add_parser("rows", help="print the count a search printed; exit 1 without one")
    count.add_argument("text")
    args = parser.parse_args(argv)
    if args.command == "rows":
        rows = search_rows(args.text)
        if rows is None:
            return 1
        print(rows)
        return 0
    credentials = tuple(Path(args.credentials).read_text().split()[:2])
    verified_path = Path(args.verified)
    verified = set(verified_path.read_text().split()) if verified_path.exists() else set()
    try:
        keys = list_keys(args.endpoint, credentials, args.bucket, args.prefix)
        lines, newly = inventory(sorted(keys), verified,
                                 lambda key: fetch_digest(args.endpoint, credentials, args.bucket, key), args.prefix)
    except (RuntimeError, ValueError, OSError, subprocess.SubprocessError) as error:
        print(f"s3.py: {error}", file=sys.stderr)
        return 1
    with open(args.out, "a") as out:
        out.write("".join(line + "\n" for line in lines))
    if newly:
        with open(verified_path, "a") as record:
            record.write("".join(key + "\n" for key in sorted(newly)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
