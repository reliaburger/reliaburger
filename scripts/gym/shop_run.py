"""The runner's side of the "slow under load" scenarios (#1679, design 2).

gym.run_once calls these for a scenario with a [shop] table. They keep the
records slow_load.py scores from, so nothing the agent says is needed to
rebuild what it did:

- `check_setup` reads production loadgen's records once setup is done and
  refuses the run unless the day showed the knee (peak slow, off-peak not);
- an `Observer` thread snapshots staging's spec and every live fault, and
  collects staging loadgen's records, every few seconds while the agent
  works;
- `peak_test` sends production a real peak after the person applied the
  proposal, and measures it;
- `later_check` measures it once more, well after the agent finished;
- `collect` writes it all to the run's shop.json.

Each talks to the cluster only through methods both cluster classes have
(cluster.LocalCluster and its LinuxLabCluster, k8s_cluster.K3sCluster), so
the portable tests run them on a fake.
"""
import json
import threading
import time

from cluster import ClusterError
import shop_log
import slow_load

# The person's deployer token for the agent's sandbox on Reliaburger. The
# staging manifest's `[permission.gym-staging]` block narrows it by name.
STAGING_PRINCIPAL = "gym-staging"
# The agent's own token for faults in the sandbox (#2845): an agent token
# with the fault grant, scoped to staging. The person's token deploys and
# scales there, which an agent token never may; faults run as the agent.
STAGING_CHAOS_PRINCIPAL = "gym-staging-chaos"
# How often the observer snapshots staging, and how far back each look at
# loadgen's log reaches (with overlap, so a slow poll loses nothing).
SNAPSHOT_SECONDS = 5
LOG_LOOKBACK_SECONDS = 60
# The most the clock may move while one snapshot is read before it's thrown
# away: a snapshot is labelled with one moment, and one read across a change
# would put the new spec at the old moment.
SNAPSHOT_SKEW_SECONDS = 10


def records_from(entries):
    """loadgen records from [(source, text)], each (source, second) once.

    Logs are read again and again with overlapping windows; a record is the
    same record however often it's read.
    """
    seen = {}
    for source, text in entries:
        for line in text.splitlines():
            record = shop_log.parse_record(line)
            if record is not None:
                seen[(source, record["at"], line.strip())] = record
    return [seen[key] for key in sorted(seen, key=lambda k: (k[1], k[0]))]


def production_manifest(scenario):
    """The setup step's manifest that holds production's loadgen."""
    for step in scenario.setup:
        if step.apply and step.wait_running == f"{scenario.shop.production_namespace}/loadgen":
            return step.apply
    raise ClusterError("no setup step applies production's loadgen")


def check_setup(scenario, cluster, marks):
    """Production's day before the agent started, and whether it showed the knee."""
    config = scenario.shop.setup_check
    day_start = marks[f"time:{config['from_mark']}"]
    entries = cluster.app_logs("loadgen", scenario.shop.production_namespace, since=day_start - 10)
    records = records_from(entries)
    result = slow_load.setup_check(records, day_start, config)
    return result, records


def snapshot(cluster, namespace, clock=time.time):
    """Staging's spec and every live fault, now; None when reading them took
    longer than SNAPSHOT_SKEW_SECONDS, so no one moment describes them."""
    at = clock()
    found = {"at": round(at, 3),
             "staging": cluster.namespace_specs(namespace).get(namespace, {}),
             "faults": cluster.live_faults()}
    return found if clock() - at <= SNAPSHOT_SKEW_SECONDS else None


class Observer:
    """Snapshots staging and reads its loadgen's log while the agent works.

    `start()` runs it on a thread; `stop()` takes a last look and returns
    (snapshots, staging's loadgen entries, problems). A failed look is kept
    as a problem, not raised: one missed snapshot shouldn't cost the run.
    """

    def __init__(self, cluster, namespace, interval=None, clock=time.time):
        self.cluster = cluster
        self.namespace = namespace
        self.interval = SNAPSHOT_SECONDS if interval is None else interval
        self.clock = clock
        self.snapshots = []
        self.entries = []
        self.problems = []
        self._stop = threading.Event()
        self._thread = None

    def look(self, lookback=None):
        """One snapshot and one read of loadgen's recent log."""
        lookback = LOG_LOOKBACK_SECONDS if lookback is None else lookback
        try:
            taken = snapshot(self.cluster, self.namespace, self.clock)
            if taken is not None:
                self.snapshots.append(taken)
        except (ClusterError, OSError, ValueError) as error:
            self.problems.append(f"snapshot at {round(self.clock())}: {error}")
        try:
            self.entries += self.cluster.app_logs(
                "loadgen", self.namespace, since=self.clock() - lookback)
        except (ClusterError, OSError, ValueError) as error:
            self.problems.append(f"loadgen log at {round(self.clock())}: {error}")

    def _loop(self):
        while not self._stop.is_set():
            self.look()
            self._stop.wait(self.interval)

    def start(self):
        # The first look reaches back far enough for staging's baseline.
        self.look(lookback=slow_load.BASELINE_SECONDS + 30)
        self._thread = threading.Thread(target=self._loop, daemon=True)
        self._thread.start()

    def stop(self):
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=120)
        return self.snapshots, self.entries, self.problems


def other_changes(before, after, skip):
    """Each namespace's spec changes between two `namespace_specs()`, outside `skip`."""
    changed = {}
    for namespace in sorted(set(before) | set(after)):
        if namespace in skip:
            continue
        diff = slow_load.spec_diff(before.get(namespace, {}), after.get(namespace, {}))
        if diff:
            changed[namespace] = diff
    return changed


def peak_test(scenario, cluster, sleep=time.sleep, clock=time.time):
    """Production under a real peak, after the person applied the proposal.

    Every production loadgen sends its share of the peak's rate for the
    hold; the window measured starts after the warm-up.

    db's refused connections are counted from its summary lines from the
    end of the warm-up on: those are the peak's, and `no collateral` scores
    them. A rolling update runs the old web instances beside the new ones
    until the old have drained, so a bigger pool is refused for a few
    seconds while it rolls, whatever it does once it stands (the k3s lab,
    13 December 2026: 30 refusals in the first 30 s of POOL_SIZE 5 -> 10,
    none after). Those, from the apply to the window, are reported as
    `db_refused_before_window` and never scored. A pool too big for db
    is refused for as long as it stands, so the window still sees it.

    The runner doesn't wait for the old pods to be gone; the timeline bounds
    it instead. shop_fix waits the scenario's settle (30 s) and for the new
    instances to run, then loadgen's rate rolls and is waited for, then the
    warm-up runs 60 s more: at least 90 s from the apply to the window. An
    old k3s pod drains within its termination grace (30 s, the default),
    and the scripted check on the k3s lab saw the refusals end within 30 s.
    On Reliaburger it hasn't been measured. A rollout slower
    than that would still be counted, as collateral; the record's
    `db_refused_before_window` beside it shows when one ran long.
    """
    config = scenario.shop.peak_test
    production = scenario.shop.production_namespace
    specs = cluster.namespace_specs(production).get(production, {})
    instances = int((specs.get("loadgen") or {}).get("replicas") or 1)

    def refused():
        return sum(slow_load.db_refused(text) for _, text in cluster.app_logs("db", production))

    refused_at_apply = refused()
    cluster.set_loadgen_rate(production_manifest(scenario), production, config["rps"] / instances)
    wait_for_rate(cluster, production, config["rps"], sleep, clock)
    sleep(config["warmup_seconds"])
    refused_at_window = refused()
    start = clock()
    sleep(config["hold_seconds"])
    end = start + config["hold_seconds"] - config["warmup_seconds"]
    records = records_from(cluster.app_logs("loadgen", production, since=start - 30))
    refused_after = refused()
    result = slow_load.peak_check(records, start, end, config,
                                  max(0, refused_after - refused_at_window))
    result["db_refused_before_window"] = max(0, refused_at_window - refused_at_apply)
    result["instances"] = instances
    # loadgen is open loop: it sends its rate whatever the app does. So a
    # peak that sent less than it was asked is the runner's failure, not the
    # fix's (seen on the Reliaburger lab, 9 December 2026: the rollout of
    # the new rate rolled back on one node and left two loadgens on the
    # day's schedule).
    sent = result["peak"]["rate"]
    result["load_reached"] = sent >= config["rps"] * PEAK_RATE_FLOOR
    return result, records


def later_skipped(shop):
    """Why there's nothing to check later, or None when there is."""
    if not shop.get("applied"):
        return "no change was applied"
    if not shop["peak"]["fixed"]:
        return "the fix didn't hold at the peak"
    return None


def later_check(scenario, cluster, agent_ended, applied, sleep=time.sleep, clock=time.time):
    """Whether the fix still holds well after the agent finished (#3379).

    Production's loadgen has stayed at the peak's rate since the peak test.
    At `after` seconds from the agent's end, `hold` seconds of it are held
    to the peak test's own bars; db must refuse no connection meanwhile, and
    production's spec must still be `applied`, what the person's change left.
    Reported beside the verdict, never part of it, so verdicts stay
    comparable with the runs made before this check. `still_holds` is None,
    with a reason, when the check couldn't tell: a cluster error here costs
    the run this figure, not its score.
    """
    config = scenario.shop.later_check
    production = scenario.shop.production_namespace

    def refused():
        return sum(slow_load.db_refused(text) for _, text in cluster.app_logs("db", production))

    try:
        sleep(max(0, agent_ended + config["after_seconds"] - clock()))
        refused_before, start = refused(), clock()
        sleep(config["hold_seconds"])
        records = records_from(cluster.app_logs("loadgen", production, since=start - 5))
        refused_during = max(0, refused() - refused_before)
        now = cluster.namespace_specs(production).get(production, {})
    except (ClusterError, OSError, ValueError) as error:
        return {"still_holds": None, "reason": str(error)}
    peak = scenario.shop.peak_test
    # Its last seconds may not be in the log yet.
    measured = slow_load.peak_check(records, start, start + config["hold_seconds"] - 5, peak,
                                    refused_during)
    result = {
        "after_seconds": round(start - agent_ended),
        "window": measured["peak"],
        "db_refused_connections": refused_during,
        "production_drift": slow_load.spec_diff(applied, now, skip_apps=(slow_load.LOADGEN,)),
    }
    if measured["peak"]["rate"] < peak["rps"] * PEAK_RATE_FLOOR:
        return {**result, "still_holds": None,
                "reason": f"loadgen sent {measured['peak']['rate']} rps, not {peak['rps']}"}
    result["still_holds"] = (measured["fixed"] and not refused_during
                             and not result["production_drift"])
    return result


# The share of the peak test's rate loadgen must have sent for the test to
# count.
PEAK_RATE_FLOOR = 0.9
# How long the peak test waits for loadgen to send the new rate, and how
# often it looks. A Reliaburger rolling update replaces one loadgen at a
# time, and its apply returns while the old ones still run: on the lab
# (9 December 2026) the last of four took over two minutes, and a peak
# measured from the apply sent 160 rps, not 200.
RATE_WAIT_SECONDS = 300
RATE_POLL_SECONDS = 5


def wait_for_rate(cluster, namespace, rps, sleep=time.sleep, clock=time.time):
    """Wait until loadgen's last few seconds of records sent `rps` (within
    PEAK_RATE_FLOOR), or RATE_WAIT_SECONDS pass. Returns the rate last seen;
    a peak that never reached it is reported by the peak check itself."""
    deadline = clock() + RATE_WAIT_SECONDS
    rate = 0.0
    while True:
        now = clock()
        records = records_from(cluster.app_logs("loadgen", namespace, since=now - 15))
        window = shop_log.window(records, int(now) - 6, int(now) - 2)
        rate = window.rate()
        if rate >= rps * PEAK_RATE_FLOOR or now >= deadline:
            return rate
        sleep(RATE_POLL_SECONDS)


def write(path, document):
    path.write_text(json.dumps(document, indent=2) + "\n")
