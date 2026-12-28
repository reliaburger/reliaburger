"""The soak's memory requests fit a quickstart node's admission budget, with
room left for a rolling surge (the third fast pass of the soak coverage plan,
#2646).

On 6 December 2026 every node of the fast tier sat at 1,404 to 1,436 MiB of
its 1,438 MiB budget from the job campaign's first minutes. A rolling
replacement that doesn't fit is refused outright and rolls back (it doesn't
make job work yield, as a fresh placement does), so soak-ws, soak-bluegreen,
the secrets apps and the soak's own generations failed their rollouts on
node 3, and everything that waited for them overran.

Bun's budget is the node's memory less `[resources] reserved_memory`
(`node_capacity` in src/bin/bun.rs). Into it go every app replica's memory
request (with its sidecars'), and every task attempt and reusable executor
the job campaign holds. This test adds them up the way the soak places them,
for the worst node, and asks for one rolling surge on top: every app the
soak rolls at a generation starting its new replica beside the old one, a
blue-green app all of its replicas.

The placement is the conservative one: an app with `replicas = "*"` has one
replica on every node, a pinned app is on its labelled node, and every other
replica could land on the same node (the scheduler put all the
single-replica apps on node 1 in that run). Short-lived job fixtures (cron,
hooks, the failing observe job) are left out: they hold their room for
seconds, and job work waits for room rather than taking an app's."""
from pathlib import Path
import re
import subprocess
import tempfile
import tomllib
import unittest

import job_soak as jobs
import test_job_soak

RELEASE = Path(__file__).resolve().parent
REPOSITORY = RELEASE.parent.parent
SUSTAINED = RELEASE / "sustained"
FEATURES = SUSTAINED / "features"

# A 2 GiB Lima guest's MemTotal: 1,997,472 kB in the 6 December record, which
# sysinfo reports as 1,950 MiB. Its nodes.json said memory_total_mb 1438.
QUICKSTART_MEMORY_MIB = 1950
# What a container task or executor reserves beside its template's memory:
# the container helper (#1957, src/bun/task_array_node.rs).
CONTAINER_HELPER_MIB = 24
# The node labels the harness writes (qualify-sustained.sh's configure_nodes
# and the ingress feature): the node each pinned app runs on.
# soak-standby is on node 1 or 3 (the 0.4.2 lanes' node-loss.sh); a node a
# label names twice counts it once.
LABELLED_NODE = {"soak-volume=writer": 2, "soak-volume=redis": 3, "soak-bluegreen=yes": 3,
                 "soak-standby=yes": (1, 3), "soak-vault=yes": 1}


def mib(text):
    """A memory request in MiB: the lower bound of a range, 0 when absent."""
    if not text:
        return 0
    match = re.fullmatch(r"(\d+)(Mi|Gi)", str(text).split("-", 1)[0].strip())
    if not match:
        raise ValueError(f"unreadable memory {text!r}")
    return int(match.group(1)) * (1024 if match.group(2) == "Gi" else 1)


def reserved_memory_mib():
    """The default `[resources] reserved_memory`, from src/config/node.rs."""
    source = (REPOSITORY / "src" / "config" / "node.rs").read_text()
    return mib(re.search(r'reserved_memory: "([^"]+)"\.to_string\(\)', source).group(1))


def admission_capacity_mib():
    return QUICKSTART_MEMORY_MIB - reserved_memory_mib()


def bash(script):
    result = subprocess.run(["bash", "-c", script], capture_output=True, text=True, check=True)
    return result.stdout


def app_tables(text):
    """{name: table} for each app in a manifest, templates rendered."""
    config = tomllib.loads(text)
    apps = dict(config.get("app", {}))
    for template in config.get("template", {}).values():
        body = re.sub(r"\$\{[a-z_]+\}", "0", template["body"])
        apps.update(tomllib.loads(body).get("app", {}))
    return apps


def ingress_apps():
    script = f'. "{FEATURES / "ingress.sh"}"; ingress_ws_manifest g0; echo; ingress_bg_manifest g0'
    return app_tables(bash(script))


def secrets_apps():
    with tempfile.TemporaryDirectory() as directory:
        script = f"""
. "{FEATURES / "secrets.sh"}"
secrets_public() {{ echo "{directory}"; }}
secrets_generation() {{ echo 0; }}
echo 'ENC[AGE:x]' > "{directory}/enc.enc"
echo 'ENC[AGE:y]' > "{directory}/namespace.enc"
secrets_write_manifest
cat "{directory}/workloads.toml"
"""
        return app_tables(bash(script))


def gitops_apps():
    """The gitops feature's repository at a step with both apps (the unsigned
    app never runs)."""
    with tempfile.TemporaryDirectory() as directory:
        script = f'. "{FEATURES / "gitops.sh"}"; gitops_write_tree "{directory}" 0 present; cat "{directory}"/soak*.toml'
        return app_tables(bash(script))


def controller_apps():
    """soak-owned as the controller applies it, at the most the harness asks for."""
    import soak_controller
    counts = bash(f'. "{FEATURES / "controller.sh"}"; for i in 0 1 2 3 4 5; do controller_count "$i"; done')
    most = max(int(count) for count in counts.split())
    return app_tables(soak_controller.manifest(most))


def node_loss_apps():
    """The 0.4.2 lanes' apps, which their hooks apply from their own manifests."""
    script = (f'repository="{REPOSITORY}"; . "{FEATURES / "standby.sh"}"; node_loss_standby_manifest; echo; '
              f'. "{FEATURES / "rehearsal.sh"}"; rehearsal_manifest; echo; '
              f'. "{FEATURES / "resilience.sh"}"; resilience_manifest')
    return app_tables(bash(script))


def podinfo_apps():
    """The tour's Deployments (examples/kubernetes/podinfo.yaml), as app tables."""
    apps = {}
    for document in (REPOSITORY / "examples" / "kubernetes" / "podinfo.yaml").read_text().split("\n---"):
        if not re.search(r"^kind: Deployment$", document, re.M):
            continue
        name = re.search(r"^  name: (\S+)$", document, re.M).group(1)
        replicas = re.search(r"^  replicas: (\d+)$", document, re.M)
        requests = re.search(r"requests:\n(?:\s+cpu: \S+\n)?\s+memory: (\S+)", document)
        apps[name] = dict(replicas=int(replicas.group(1)) if replicas else 1,
                          memory=requests.group(1) if requests else None)
    return apps


def soak_apps():
    """Every app the soak runs, by name: the soak's, each feature's (all of
    them, kitchen too), the ones the hooks write, and the tour's."""
    apps = app_tables((SUSTAINED / "soak-workloads.toml").read_text())
    for manifest in sorted(FEATURES.glob("*.toml")):
        apps.update(app_tables(manifest.read_text()))
    apps.update(ingress_apps())
    apps.update(secrets_apps())
    apps.update(gitops_apps())
    apps.update(controller_apps())
    apps.update(node_loss_apps())
    apps.update(podinfo_apps())
    return apps


def request(table):
    """One replica's memory request, its sidecars' included."""
    sidecars = table.get("sidecar") or []
    if isinstance(sidecars, dict):
        sidecars = list(sidecars.values())
    return mib(table.get("memory")) + sum(mib(sidecar.get("memory")) for sidecar in sidecars)


def most_replicas(table):
    autoscale = table.get("autoscale") or {}
    return int(autoscale.get("max", table.get("replicas", 1)))


# Apps whose spec never changes once they run, so nothing rolls them: the
# controller (its manifest has no generation), soak-owned (the controller
# changes only its count, which scales it), soak-git-b (deleted and
# declared again, never changed) and the 0.4.2 lanes' apps (applied once
# from their own manifests, which no generation changes).
NEVER_ROLLED = {"soak-controller", "soak-owned", "soak-git-b", "soak-standby", "soak-vault", "soak-spread"}


def surge(table, replicas_here, name=None):
    """What rolling one app adds on a node for a moment: one replica beside the
    old, or a blue-green app's whole green beside its blue."""
    if name in NEVER_ROLLED:
        return 0
    strategy = (table.get("deploy") or {}).get("strategy")
    return request(table) * (replicas_here if strategy == "blue-green" else min(replicas_here, 1))


def worst_node_apps(apps):
    """(steady, surge) MiB on the worst node, under the conservative placement."""
    worst = None
    for node in (1, 2, 3):
        steady = rolling = 0
        for name, table in apps.items():
            if table.get("replicas") == "*":
                here = 1
            else:
                labels = (table.get("placement") or {}).get("required") or []
                pinned = []
                for label in labels:
                    nodes = LABELLED_NODE.get(label, ())
                    pinned += nodes if isinstance(nodes, tuple) else [nodes]
                here = most_replicas(table) if not pinned or node in pinned else 0
            steady += request(table) * here
            rolling += surge(table, here, name)
        if worst is None or steady + rolling > sum(worst):
            worst = (steady, rolling)
    return worst


def job_campaign_mib():
    """What the job campaign's target load holds on a node at most: each of
    its six standing runs at its per-node concurrency."""
    with tempfile.TemporaryDirectory() as directory:
        campaign = jobs.Campaign(Path(directory) / "jobs", test_job_soak.FakeAPI(), [], "token", load="target",
                                 target_rate=jobs.DEFAULT_TARGET_RATE)
        total = 0
        for mode in jobs.MODES:
            for profile in ("short", "long"):
                definition = campaign.body(campaign.prepare(mode, profile, "work", 100))["definition"]
                helper = 0 if mode == "process" else CONTAINER_HELPER_MIB
                total += definition["tasks"]["per_node_concurrency"] * (mib(definition["template"]["memory"]) + helper)
        return total


class AdmissionBudget(unittest.TestCase):
    def test_the_capacity_is_a_two_gib_guest_less_the_default_reservation(self):
        # The 6 December fast tier's nodes.json: memory_total_mb 1438 on every node.
        self.assertEqual(admission_capacity_mib(), 1438)

    def test_every_soak_app_is_counted(self):
        apps = soak_apps()
        for name in ("soak-writer", "soak-autoscale", "soak-ws", "soak-bluegreen", "soak-secret",
                     "soak-secret-ns", "soak-kitchen", "soak-mtls-a", "frontend", "redis", "soak-git-a",
                     "soak-git-b", "soak-controller", "soak-owned", "soak-standby", "soak-vault",
                     "soak-spread"):
            self.assertIn(name, apps)
        # The kitchen's sidecar counts with its app.
        self.assertGreater(request(apps["soak-kitchen"]), mib(apps["soak-kitchen"]["memory"]))

    def test_the_worst_node_fits_its_apps_the_job_campaign_and_a_rolling_surge(self):
        steady, rolling = worst_node_apps(soak_apps())
        jobs_held = job_campaign_mib()
        capacity = admission_capacity_mib()
        self.assertLessEqual(steady + rolling + jobs_held, capacity,
                             f"apps {steady} MiB + surge {rolling} MiB + job campaign {jobs_held} MiB "
                             f"> the node's {capacity} MiB")

    def test_the_6_december_job_campaign_would_not_have_fitted(self):
        # The regression: sixteen process executors a node left the apps no
        # room to roll (the record's node 3: 1,436 of 1,438 MiB).
        saved = dict(jobs.TARGET_CAPS)
        try:
            jobs.TARGET_CAPS["process"] = 16
            steady, rolling = worst_node_apps(soak_apps())
            self.assertGreater(steady + rolling + job_campaign_mib(), admission_capacity_mib())
        finally:
            jobs.TARGET_CAPS.clear()
            jobs.TARGET_CAPS.update(saved)


if __name__ == "__main__":
    unittest.main()
