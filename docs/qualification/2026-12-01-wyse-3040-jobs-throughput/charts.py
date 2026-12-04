"""Draw this record's charts from resources.csv and jobs/*.json.

Run from the repository root:

    python3 -I docs/qualification/2026-12-01-wyse-3040-jobs-throughput/charts.py

It reuses the soak charts' drawing code (scripts/release/soak_charts.py), so the
SVGs follow the reader's light or dark setting the same way, and the same input
always gives the same bytes.
"""
import csv
import json
import sys
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parents[2] / "scripts" / "release"))
import soak_charts  # noqa: E402

START = datetime(2026, 12, 1, 8, 50, 43, tzinfo=timezone.utc)
END = datetime(2026, 12, 1, 16, 49, 0, tzinfo=timezone.utc)
NODES = {"10.77.0.11": "wyse-1", "10.77.0.12": "wyse-2", "10.77.0.13": "wyse-3"}
KEY = (("step", "an hour-long window starts"),)


def when(text):
    return datetime.strptime(text, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)


def offset(moment):
    return (moment - START).total_seconds()


def rows():
    with open(HERE / "resources.csv", newline="") as handle:
        for row in csv.DictReader(handle):
            moment = when(row["ts"])
            if START <= moment <= END and row["node"] in NODES:
                yield moment, row


def series():
    """Per node, [(offset, row, previous row)]: rates need the sample before."""
    out, last = {name: [] for name in NODES.values()}, {}
    for moment, row in rows():
        name = NODES[row["node"]]
        out[name].append((offset(moment), row, last.get(name)))
        last[name] = (moment, row)
    return out


def line(data, value):
    lines = []
    for slot, (name, samples) in enumerate(data.items(), start=1):
        points = []
        for at, row, previous in samples:
            result = value(row, previous)
            if result is not None:
                points.append((at, result))
        lines.append((name, slot, points))
    return lines


def per_minute(field, scale):
    def value(row, previous):
        if previous is None:
            return None
        moment, before = previous
        minutes = (when(row["ts"]) - moment).total_seconds() / 60
        delta = float(row[field]) - float(before[field])
        # A reboot resets the counters; leave that sample out.
        return delta * scale / minutes if minutes > 0 and delta >= 0 else None
    return value


def busy(row, previous):
    if previous is None:
        return None
    _, before = previous
    total = float(row["cpu_total_j"]) - float(before["cpu_total_j"])
    work = float(row["cpu_busy_j"]) - float(before["cpu_busy_j"])
    return 100 * work / total if total > 0 and work >= 0 else None


def window_marks():
    marks = []
    for report in sorted((HERE / "jobs").glob("w*.json")):
        data = json.loads(report.read_text())
        marks.append((offset(when(data["started_at"])), "step", data["scenario"]))
    return marks


CHARTS = (
    ("memory-available.svg", "Memory available per node", "MiB (of 1,875)",
     lambda row, _: float(row["memavail_kb"]) / 1024),
    ("bun-rss.svg", "Bun resident memory per node", "MiB",
     lambda row, _: float(row["bun_rss_kb"]) / 1024),
    ("emmc-writes.svg", "eMMC writes per node", "MB a minute",
     per_minute("sectors_w", 512 / 1e6)),
    ("root-used.svg", "Root file system used per node", "MB (of 12,186)",
     lambda row, _: float(row["root_used_mb"])),
    ("cpu-busy.svg", "CPU busy per node", "% of 4 cores", busy),
    ("soc-temperature.svg", "SoC temperature per node", "°C",
     lambda row, _: float(row["soc_temp_mc"]) / 1000),
    ("cpu0-clock.svg", "CPU 0 clock per node", "MHz",
     lambda row, _: float(row["cpu0_khz"]) / 1000),
    ("io-pressure.svg", "I/O pressure per node (some, 60 s average)", "% of time",
     lambda row, _: float(row["io_psi60"])),
)


def main():
    data, marks = series(), window_marks()
    duration = offset(END)
    target = HERE / "charts"
    target.mkdir(exist_ok=True)
    for name, title, unit, value in CHARTS:
        svg = soak_charts.draw(title, unit, line(data, value), duration, marks, key=KEY)
        (target / name).write_text(svg)
        print(target / name)


if __name__ == "__main__":
    main()
