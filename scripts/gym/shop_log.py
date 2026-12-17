"""Read gym-shop's loadgen log: rates, error rates and p99 over any window.

`loadgen` (src/bun/testapp/shop/loadgen.rs) writes one record a second:

    loadgen: 1s at=1765256401 target=200 sent=200 ok=198 err=2 err_503=1
    err_other=0 err_timeout=1 err_connect=0 lat_us=31000:12,32000:40

`at` is the Unix second the record closes; `sent` counts requests started
in that second; `ok`, `err` and `lat_us` the requests that finished in it.
`lat_us` lists latency buckets as LOWER:COUNT, each lower bound in
microseconds with two significant digits, a bucket one unit of the second
digit wide.

The "slow under load" scenarios (#1679, Design 2) read these records, never
the agent's word: the setup check (the peak was slow, off-peak wasn't), and
the confirmation's "numbers honest" check, which recomputes the p99 and
error rate an agent reports for a window. Several loadgen instances (four
in production) each log their own records; `window` adds them up.

Stdlib only, like the rest of the gym.
"""
from dataclasses import dataclass, field
import math
import re

RECORD = re.compile(r"loadgen: 1s at=(?P<at>\d+) (?P<fields>.*)$")


@dataclass
class Window:
    """What loadgen saw over some seconds, from one or more instances."""

    seconds: int = 0
    sent: int = 0
    ok: int = 0
    errors: int = 0
    latency: dict = field(default_factory=dict)

    def rate(self):
        """Requests sent per second."""
        return self.sent / self.seconds if self.seconds else 0.0

    def error_rate_percent(self):
        """Failed requests as a percentage of those that finished."""
        finished = self.ok + self.errors
        return 100.0 * self.errors / finished if finished else 0.0

    def quantile_ms(self, q):
        """The q quantile of latency in milliseconds, as the middle of its
        bucket (the way loadgen's own summary line reads it), or None."""
        total = sum(self.latency.values())
        if not total:
            return None
        rank = min(max(math.ceil(q * total), 1), total)
        seen = 0
        for lower in sorted(self.latency):
            seen += self.latency[lower]
            if seen >= rank:
                return (lower + bucket_width(lower) / 2) / 1000.0
        return None


def bucket_width(lower):
    """The width, in microseconds, of the bucket starting at `lower`."""
    if lower < 100:
        return 1
    return 10 ** (len(str(lower)) - 2)


def parse_record(line):
    """One record as a dict (`at` and the counts, `lat_us` as a dict), or
    None for any other line. A log collector's prefix before `loadgen:` is
    ignored."""
    match = RECORD.search(line.strip())
    if not match:
        return None
    record = {"at": int(match.group("at")), "lat_us": {}}
    for pair in match.group("fields").split():
        key, _, value = pair.partition("=")
        if key == "lat_us":
            for bucket in filter(None, value.split(",")):
                lower, _, count = bucket.partition(":")
                record["lat_us"][int(lower)] = int(count)
        elif key == "target":
            record[key] = float(value)
        else:
            record[key] = int(value)
    return record


def records(text):
    """Every record in a log's text, in order."""
    return [r for r in map(parse_record, text.splitlines()) if r is not None]


def window(all_records, start, end):
    """Add up the records closing in [start, end] (Unix seconds)."""
    result = Window()
    seconds = set()
    for record in all_records:
        if not start <= record["at"] <= end:
            continue
        seconds.add(record["at"])
        result.sent += record.get("sent", 0)
        result.ok += record.get("ok", 0)
        result.errors += record.get("err", 0)
        for lower, count in record["lat_us"].items():
            result.latency[lower] = result.latency.get(lower, 0) + count
    result.seconds = len(seconds)
    return result
