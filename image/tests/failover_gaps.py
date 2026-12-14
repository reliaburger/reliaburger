#!/usr/bin/env python3
"""The QEMU failover lane's prober and judge (#2109, failover-trio.sh).

    failover_gaps.py probe URL LOG [--every SECONDS]
        Ask URL for an answer every SECONDS (0.2 by default) until killed,
        over one kept-alive connection as a browser would, appending one
        line per try to LOG: the Unix time in milliseconds
        and `ok` (any HTTP status, a 404 for an unknown host among them) or
        `fail` and why. Only the holder's Wrapper answers on the failover
        address, so any status proves the address arrived somewhere.

    failover_gaps.py gap LOG SINCE_MS BUDGET_S
        The longest stretch after SINCE_MS with no answer, ending at the
        first answer after it, in seconds, as one JSON line. Exits 1 when
        it's over BUDGET_S, or when nothing answered after SINCE_MS.

    failover_gaps.py holder LISTING NAME
        The node holding address NAME in `relish addresses -o json`'s
        output, or exits 1 when none does.
"""

import http.client
import json
import sys
import time
import urllib.parse


def parse_log(text):
    """(unix_ms, ok) for each line of a probe log; bad lines are skipped."""
    samples = []
    for line in text.splitlines():
        fields = line.split(None, 2)
        if len(fields) < 2 or not fields[0].isdigit():
            continue
        samples.append((int(fields[0]), fields[1] == "ok"))
    return samples


def longest_gap(samples, since_ms):
    """The longest time, in seconds, between two answers after since_ms,
    counting from since_ms itself, or None when nothing answered after it.

    A fault at since_ms that never lets an answer through is a gap with no
    end, which is a failure however short the log is.
    """
    last_ok = since_ms
    longest = 0
    answered = False
    for at, ok in sorted(samples):
        if at < since_ms or not ok:
            continue
        longest = max(longest, at - last_ok)
        last_ok = at
        answered = True
    return longest / 1000 if answered else None


def holder_of(listing, name):
    """The holder of address `name` in a `relish addresses -o json` answer,
    which may come bare or in the `{"ok", "data"}` envelope."""
    data = listing.get("data", listing) if isinstance(listing, dict) else {}
    for address in data.get("addresses", []):
        if address.get("name") == name:
            return address.get("holder")
    return None


def probe(url, log, every, tries=None):
    """Ask url for an answer every `every` seconds over one kept-alive
    connection, as a browser holds one, opening a new one only when the
    server closed it or a try failed. A request on a kept-alive connection
    that the server closed before it could read it is sent once more on a
    fresh one, as HTTP clients do for an idempotent request; one that fails
    on a fresh connection is a failure. `tries` stops after that many."""
    parts = urllib.parse.urlsplit(url)
    path = parts.path or "/"
    connection = None
    done = 0
    while tries is None or done < tries:
        started = time.time()
        outcome = None
        for _attempt in range(2):
            reused = connection is not None
            if connection is None:
                connection = http.client.HTTPConnection(parts.hostname, parts.port or 80, timeout=1)
            try:
                connection.request("GET", path, headers={"host": parts.hostname})
                answer = connection.getresponse()
                answer.read()
                outcome = f"ok {answer.status}"
                if answer.will_close:
                    connection.close()
                    connection = None
                break
            except (http.client.HTTPException, OSError) as error:
                connection.close()
                connection = None
                outcome = f"fail {error}"
                if not reused:
                    break
        with open(log, "a", encoding="utf-8") as out:
            out.write(f"{int(started * 1000)} {outcome}\n")
        done += 1
        time.sleep(max(0.0, every - (time.time() - started)))


def main(argv):
    if len(argv) >= 3 and argv[0] == "probe":
        every = float(argv[4]) if len(argv) == 5 and argv[3] == "--every" else 0.2
        probe(argv[1], argv[2], every)
        return 0
    if len(argv) == 4 and argv[0] == "gap":
        with open(argv[1], encoding="utf-8") as log:
            gap = longest_gap(parse_log(log.read()), int(argv[2]))
        budget = float(argv[3])
        print(json.dumps({"gap_s": gap, "budget_s": budget}))
        return 0 if gap is not None and gap <= budget else 1
    if len(argv) == 3 and argv[0] == "holder":
        with open(argv[1], encoding="utf-8") as listing:
            holder = holder_of(json.load(listing), argv[2])
        if not holder:
            return 1
        print(holder)
        return 0
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
