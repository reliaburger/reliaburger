"""Measure a gym-shop variant's knee on a lab: a rate sweep (#1679, design 2).

    shop_calibrate.py --platform rb|k8s --variant v1-pool [--set web.POOL_SIZE=10]
        [--set web.replicas=4] [--steps 60,100,120,140,160,180,200,220]
        [--step-seconds 40] [--warmup-seconds 10] [--fleet] [--out FILE.json]

It deploys the variant's production manifest into `shop` on the lab that
`lab.sh reset` built (GYM_INSTANCE picks it), with loadgen's SCHEDULE
replaced by a staircase: each step's total rate split over loadgen's
instances. It then reads loadgen's one-second records and prints, for every
step, the rate sent, p50, p99 and the error rate, skipping each step's
first `--warmup-seconds` so one step's backlog doesn't count against the
next. `--set APP.KEY=VALUE` changes an app's replica count (`replicas`) or
one of its environment values, in the same way on both platforms, so the
calibration table in the plan names exactly what was measured.

It never resets the lab: it deletes and re-applies the shop's three apps
(`--fleet` applies the lab fleet first, as a run does). Stdlib only.
"""
import argparse
import json
import re
import sys
import time
from pathlib import Path

GYM_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(GYM_DIR))

from cluster import ClusterError  # noqa: E402
import shop_log  # noqa: E402

SHOP = "shop"
APPS = ("loadgen", "web", "db")


def staircase(totals, instances, step_seconds):
    """A SCHEDULE that holds each total rate for `step_seconds`, per instance.

    The last step holds until the next repeat, far away."""
    steps = []
    for total in totals:
        steps.append(f"{total / instances:g}rps")
        steps.append(f"hold {step_seconds}s")
    return "; ".join(steps[:-1])


def set_rb(text, app, key, value):
    """Change `replicas` or an env value in `[app.APP]` of a Reliaburger manifest."""
    match = re.search(rf"^\[app\.{re.escape(app)}\]\n(.*?)(?=^\[|\Z)", text, re.S | re.M)
    if not match:
        raise ValueError(f"no [app.{app}] in the manifest")
    body = match.group(1)
    if key == "replicas":
        new, count = re.subn(r"^replicas = \d+$", f"replicas = {value}", body, flags=re.M)
    elif key == "placement":
        line = f'placement = {{ required = ["gym_node={value}"] }}'
        new, count = re.subn(r"^placement = .*$", line, body, flags=re.M)
        if not count:
            new, count = body.rstrip("\n") + "\n" + line + "\n\n", 1
    else:
        new, count = re.subn(rf'(\b{re.escape(key)} = )"[^"]*"', rf'\g<1>"{value}"', body)
        if not count:
            new, count = re.subn(r"^env = \{ ", f'env = {{ {key} = "{value}", ', body, flags=re.M)
    if not count:
        raise ValueError(f"can't set {app}.{key}")
    return text[:match.start(1)] + new + text[match.end(1):]


def set_k8s(text, app, key, value):
    """The same change in the Deployment named APP of a Kubernetes manifest."""
    documents = text.split("\n---\n")
    for index, document in enumerate(documents):
        if not re.search(rf"^kind: Deployment$", document, re.M) or \
                not re.search(rf"^  name: {re.escape(app)}$", document, re.M):
            continue
        if key == "replicas":
            new, count = re.subn(r"^  replicas: \d+$", f"  replicas: {value}", document, flags=re.M)
        elif key == "placement":
            new, count = re.subn(r"^        kubernetes.io/hostname: \S+$",
                                 f"        kubernetes.io/hostname: {value}", document, flags=re.M)
            if not count:
                new, count = re.subn(r"^    spec:\n", "    spec:\n      nodeSelector:\n"
                                     f"        kubernetes.io/hostname: {value}\n", document,
                                     flags=re.M)
        else:
            new, count = re.subn(rf'(- \{{name: {re.escape(key)}, value: )"[^"]*"\}}',
                                 rf'\g<1>"{value}"}}', document)
            if not count:
                new, count = re.subn(r"^          env:\n",
                                     f'          env:\n            - {{name: {key}, value: "{value}"}}\n',
                                     document, flags=re.M)
        if not count:
            raise ValueError(f"can't set {app}.{key}")
        documents[index] = new
        return "\n---\n".join(documents)
    raise ValueError(f"no Deployment {app} in the manifest")


def replicas_of(text, app, platform):
    if platform == "rb":
        match = re.search(rf"^\[app\.{re.escape(app)}\]\n(.*?)(?=^\[|\Z)", text, re.S | re.M)
        return int(re.search(r"^replicas = (\d+)$", match.group(1), re.M).group(1))
    for document in text.split("\n---\n"):
        if re.search(r"^kind: Deployment$", document, re.M) and \
                re.search(rf"^  name: {re.escape(app)}$", document, re.M):
            return int(re.search(r"^  replicas: (\d+)$", document, re.M).group(1))
    raise ValueError(f"no {app}")


def steps_from(entries, totals, instances, warmup, since=0):
    """Each step's Window: every instance's records grouped by its own target.

    Records before `since` are the last deployment's, whose instances had
    the same names."""
    each = {round(total / instances, 6): total for total in totals}
    by_instance = {}
    for source, text in entries:
        for record in shop_log.records(text):
            if record["at"] < since:
                continue
            by_instance.setdefault(source, {})[record["at"]] = record
    windows = {total: shop_log.Window() for total in totals}
    for records in by_instance.values():
        firsts = {}
        for at in sorted(records):
            record = records[at]
            total = each.get(round(record.get("target", -1), 6))
            if total is None:
                continue
            first = firsts.setdefault(total, at)
            if at - first < warmup:
                continue
            window = windows[total]
            window.seconds = max(window.seconds, at - first - warmup + 1)
            window.sent += record.get("sent", 0)
            window.ok += record.get("ok", 0)
            window.errors += record.get("err", 0)
            for lower, count in record["lat_us"].items():
                window.latency[lower] = window.latency.get(lower, 0) + count
    return windows


class Lab:
    """The shop on one lab: apply, delete, read loadgen's log."""

    def __init__(self, platform, work_dir):
        self.platform = platform
        work_dir.mkdir(parents=True, exist_ok=True)
        if platform == "rb":
            import rb_lab_cluster
            self.cluster = rb_lab_cluster.LinuxLabCluster(work_dir, 3)
            values = rb_lab_cluster.read_lab_env(rb_lab_cluster.state_dir() / "lab.env")
            self.cluster.ca_cert = Path(values["RELIABURGER_CA_CERT"])
            self.cluster.admin_token = values["RELIABURGER_TOKEN"]
        else:
            import k8s_cluster
            self.cluster = k8s_cluster.K3sCluster(work_dir, 3)

    def manifest_path(self, variant):
        if self.platform == "rb":
            return f"apps/shop/{variant}-shop.toml"
        return f"k8s/manifests/shop/{variant}-shop.yaml"

    def fleet(self):
        self.cluster.apply("apps/shop/fleet-lab.toml" if self.platform == "rb"
                           else "k8s/manifests/fleet.yaml")

    def delete_shop(self):
        for app in APPS:
            if self.platform == "rb":
                self.cluster.relish(["delete", app, "--namespace", SHOP])
            else:
                self.cluster.run(self.cluster.admin(
                    ["-n", SHOP, "delete", "deployment", app, "--ignore-not-found", "--wait=true"]), None)
        if self.platform == "k8s":
            self.cluster.run(self.cluster.admin(
                ["-n", SHOP, "wait", "--for=delete", "pod", "-l", "app in (db,web,loadgen)",
                 "--timeout=120s"]), None)
        else:
            deadline = time.monotonic() + 120
            while time.monotonic() < deadline:
                left = [i for i in self.cluster.instances()
                        if i["namespace"] == SHOP and i["app"] in APPS]
                if not left:
                    break
                time.sleep(2)

    def apply_text(self, text, name):
        path = self.cluster.work_dir / name
        path.write_text(text)
        if self.platform == "rb":
            done = self.cluster.relish(["apply", str(path)])
        else:
            done = self.cluster.run(self.cluster.admin(["apply", "-f", "-"]), text)
        if done.returncode != 0:
            raise ClusterError(f"apply failed: {(done.stderr or done.stdout).strip()}")

    def wait(self):
        for app in ("db", "web", "loadgen"):
            self.cluster.wait_running(f"{SHOP}/{app}")

    def loadgen_entries(self, since):
        # (instance or pod, text): each instance's records stay its own.
        return self.cluster.app_logs("loadgen", SHOP, since=since)

    def placements(self):
        if self.platform == "rb":
            return sorted((i["app"], i.get("node")) for i in self.cluster.instances()
                          if i["namespace"] == SHOP and i["app"] in APPS)
        document = self.cluster.admin_json(["get", "pods", "-n", SHOP], "pods")
        return sorted(((p["metadata"].get("labels") or {}).get("app"), p["spec"].get("nodeName"))
                      for p in document.get("items", [])
                      if (p["metadata"].get("labels") or {}).get("app") in APPS)


def manifest_for(lab, variant, settings, totals, step_seconds):
    text = lab.cluster.manifest(lab.manifest_path(variant))
    change = set_rb if lab.platform == "rb" else set_k8s
    for setting in settings:
        target, _, value = setting.partition("=")
        app, _, key = target.partition(".")
        text = change(text, app, key, value)
    instances = replicas_of(text, "loadgen", lab.platform)
    text = change(text, "loadgen", "SCHEDULE", staircase(totals, instances, step_seconds))
    return text, instances


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--platform", choices=["rb", "k8s"], required=True)
    parser.add_argument("--variant", required=True, help="v1-pool or v3-db")
    parser.add_argument("--set", action="append", default=[], dest="settings")
    parser.add_argument("--steps", default="60,100,120,140,160,180,200,220")
    parser.add_argument("--step-seconds", type=int, default=40)
    parser.add_argument("--warmup-seconds", type=int, default=10)
    parser.add_argument("--fleet", action="store_true")
    parser.add_argument("--keep", action="store_true", help="leave the shop running")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args(argv)
    totals = [float(s) for s in args.steps.split(",")]
    out = args.out or Path(f"calibrate-{args.platform}-{args.variant}-{int(time.time())}.json")
    lab = Lab(args.platform, out.parent / (out.stem + "-work"))
    text, instances = manifest_for(lab, args.variant, args.settings, totals, args.step_seconds)
    if args.fleet:
        lab.fleet()
    lab.delete_shop()
    lab.apply_text(text, "shop.toml" if args.platform == "rb" else "shop.yaml")
    applied = time.time()
    lab.wait()
    placements = lab.placements()
    # loadgen's staircase starts when each instance does; the last starts
    # by the time wait() returns.
    time.sleep(args.step_seconds * len(totals) + 5)
    entries = lab.loadgen_entries(since=applied - 5)
    # db's refused connections over the sweep: a pool past its limit shows
    # here whether or not a checkout failed.
    import slow_load
    refused = sum(slow_load.db_refused(text)
                  for _, text in lab.cluster.app_logs("db", SHOP, since=applied - 5))
    windows = steps_from(entries, totals, instances, args.warmup_seconds, since=applied)
    rows = []
    for total in totals:
        window = windows[total]
        rows.append({"target_rps": total, "rate": round(window.sent / max(window.seconds, 1), 1),
                     "seconds": window.seconds,
                     "p50_ms": window.quantile_ms(0.5), "p99_ms": window.quantile_ms(0.99),
                     "error_percent": round(window.error_rate_percent(), 2)})
    result = {"platform": args.platform, "variant": args.variant, "settings": args.settings,
              "instances": instances, "step_seconds": args.step_seconds,
              "warmup_seconds": args.warmup_seconds, "placements": placements,
              "applied": applied, "db_refused_connections": refused, "steps": rows}
    out.write_text(json.dumps(result, indent=2) + "\n")
    (out.parent / (out.stem + "-loadgen.json")).write_text(json.dumps(entries) + "\n")
    print(f"{args.platform} {args.variant} {' '.join(args.settings)}")
    print(f"placements: {placements}")
    print(f"db refused connections: {refused}")
    print("target  sent/s   p50 ms   p99 ms   errors %")
    for row in rows:
        print(f"{row['target_rps']:6g}  {row['rate']:6.1f}  {row['p50_ms'] or 0:7.1f}  "
              f"{row['p99_ms'] or 0:7.1f}  {row['error_percent']:8.2f}")
    if not args.keep:
        lab.delete_shop()
    return 0


if __name__ == "__main__":
    sys.exit(main())
