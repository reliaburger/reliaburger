"""The Reliaburger Linux lab (#1679, design 2), against fakes; and a live smoke.

The portable tests render rb-lab/lab.sh's steps with GYM_LAB_DRY_RUN=1, drive
LinuxLabCluster with a recording `run`, and check that a scenario chooses
where it runs. They run in `make test-ci-scripts`.

`LiveLab` runs only with GYM_LAB_LIVE=linux-lab, on a lab `lab.sh create`
made (docs/testing.md): a fresh three-node cluster, a BusyBox app on runc, a
read-only solver token that's refused a fault and audited, and the admin's
delay fault, which only the lab's [testing] policy allows.
"""
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
import unittest
from unittest import mock

import cluster as cluster_module
import gym
import instance as instance_module
import k8s_cluster
import rb_lab_cluster
import scenario

# The module's tests share one temporary directory, removed when they
# finish (#3039).
from module_tmp import setUpModule, tearDownModule  # noqa: E402,F401

GYM_DIR = Path(__file__).resolve().parent
LAB = GYM_DIR / "rb-lab" / "lab.sh"
PINS = k8s_cluster.read_versions()


def dry_run(*args, **env):
    inherited = {key: value for key, value in os.environ.items()
                 if key not in ("GYM_INSTANCE", "GYM_RB_LAB_PREFIX", "GYM_RB_LINUX_BINARIES",
                                "GYM_RB_RELISH")}
    return subprocess.run(
        [str(LAB), *args], capture_output=True, text=True, check=False,
        env={**inherited, "GYM_LAB_DRY_RUN": "1", "GYM_RB_HOME": tempfile.mkdtemp(), **env},
    )


def names_in(steps):
    """Every lab VM a rendered step names, and every host port it forwards or tunnels."""
    vms = set(re.findall(r"(?:create --name|shell|delete --force|SSHLocalPort}}) (gymrb(?:-\d)?-[123])\b", steps))
    ports = set(re.findall(r'"hostPort": (\d+)', steps))
    ports |= set(re.findall(r"--(?:api|ingress)-port (\d+)", steps))
    return vms, ports


class LabScript(unittest.TestCase):
    def test_create_makes_three_vms_from_the_k3s_labs_template_forwarding_only_the_api(self):
        shown = dry_run("create")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        steps = shown.stdout
        self.assertEqual(steps.count("limactl create"), 3)
        self.assertEqual(steps.count(str(GYM_DIR / "k8s" / "lima.yaml")), 3)
        self.assertEqual(steps.count('"hostPort"'), 1)
        self.assertIn('"guestPort": 9117, "hostIP": "127.0.0.1", "hostPort": 17117', steps)
        # The packages a node needs go on once, so no reset waits on apt.
        self.assertEqual(steps.count("apt-get install -y -qq runc uidmap"), 3)

    def test_reset_builds_a_fresh_cluster_with_setup_over_ssh(self):
        shown = dry_run("reset", "--nodes", "2")
        self.assertEqual(shown.returncode, 0, shown.stderr)
        steps = shown.stdout
        remove = steps.index("--remove --yes")
        setup = steps.index("--advertise")
        self.assertLess(remove, setup)
        # The removal names every VM; the setup only the scenario's nodes.
        removal = steps[:remove].rsplit("setup --ssh ", 1)[1]
        self.assertEqual(removal.count("@127.0.0.1:"), 3)
        build = steps[setup:].split("\n", 1)[0]
        self.assertIn("--name gymrb --api-port 26100 --ingress-port 26108", build)
        self.assertNotIn("--development-binaries", build)
        self.assertEqual(steps[:setup].rsplit("setup --ssh ", 1)[1].count("@127.0.0.1:"), 2)
        self.assertIn("RELIABURGER_HOME=", steps)

    def test_reset_opens_workload_faults_on_each_node_and_nothing_on_nodes(self):
        steps = dry_run("reset", "--nodes", "3").stdout
        # People's workload faults, and an agent token's with the fault
        # grant (#2845), which the game day and the staging faults use.
        self.assertEqual(steps.count('allowed_operations = ["inject_workload_faults", '
                                     '"inject_agent_workload_faults"]'), 3)
        self.assertNotIn("alter_node_state", steps)
        # Each node restarts once, and once more only if the first try failed.
        self.assertEqual(steps.count("{ systemctl restart reliaburger.service ||"), 3)
        # Setup's own default policy table is replaced, not duplicated.
        self.assertIn("awk '/^\\[/ { skip = ($0 ~ /^\\[testing[].]/) } !skip'", steps)
        self.assertLess(steps.index("restart reliaburger"), steps.index("wait for 3/3 voters"))
        self.assertIn("relish delete hello", steps)

    def test_reset_labels_each_node_with_the_k3s_labs_name_for_it(self):
        # So the shop's manifests pin an app to the same machine on both
        # labs: gym_node=gym-2 here, kubernetes.io/hostname: gym-2 on k3s.
        steps = dry_run("reset", "--nodes", "3").stdout
        for index in (1, 2, 3):
            vm = steps.index(f"limactl shell gymrb-{index} sudo sh -c f=/etc/reliaburger/node.toml")
            self.assertIn(f'print "gym_node = \\"gym-{index}\\""', steps[vm:vm + 400])

    def test_development_binaries_go_to_setup(self):
        steps = dry_run("reset", "--nodes", "1", GYM_RB_LINUX_BINARIES="/tmp/linux").stdout
        self.assertIn("--development-binaries /tmp/linux", steps)

    def test_the_lab_refuses_more_nodes_than_it_has(self):
        for wrong in ("0", "4", "x"):
            self.assertNotEqual(dry_run("reset", "--nodes", wrong).returncode, 0, wrong)

    def test_tools_fetches_the_published_relish_and_checks_it(self):
        steps = dry_run("tools").stdout
        self.assertIn(f"releases/download/v{PINS['RELIABURGER_VERSION']}/SHA256SUMS", steps)
        self.assertIn(f"releases/download/v{PINS['RELIABURGER_VERSION']}/relish-", steps)
        self.assertIn("+ check relish-", steps)

    def test_status_and_delete_name_only_the_labs_vms(self):
        status = dry_run("status")
        self.assertEqual(status.returncode, 0, status.stderr)
        for vm in ("gymrb-1", "gymrb-2", "gymrb-3"):
            self.assertIn(f"{vm}:", status.stdout)
        self.assertIn("council status", status.stdout)
        delete = dry_run("delete").stdout
        self.assertEqual(delete.count("delete --force gymrb-"), 3)
        self.assertIn("instance-1", delete)

    def test_a_prefix_that_isnt_a_plain_name_is_refused(self):
        for wrong in ("Bench", "a b", "x;rm", "-x", "reliaburger-test", "a" * 25):
            shown = dry_run("create", GYM_RB_LAB_PREFIX=wrong)
            self.assertNotEqual(shown.returncode, 0, wrong)
            self.assertNotIn("limactl", shown.stdout)
            with mock.patch.dict(os.environ, {"GYM_RB_LAB_PREFIX": wrong}):
                with self.assertRaises(cluster_module.ClusterError):
                    rb_lab_cluster.lab_prefix()

    def test_an_instance_that_isnt_a_small_number_is_refused(self):
        for wrong in ("0", "10", "two", "2;x"):
            self.assertNotEqual(dry_run("create", GYM_INSTANCE=wrong).returncode, 0, wrong)

    def every_step(self, **env):
        home = tempfile.mkdtemp()
        shown = [dry_run(*command, GYM_RB_HOME=home, **env)
                 for command in (("create",), ("reset", "--nodes", "3"), ("status",), ("delete",))]
        for step in shown:
            self.assertEqual(step.returncode, 0, step.stderr)
        return "".join(step.stdout for step in shown)

    def test_the_lab_and_the_gym_derive_the_same_names(self):
        for number in (1, 2, instance_module.MAXIMUM):
            steps = self.every_step(GYM_INSTANCE=str(number))
            vms, ports = names_in(steps)
            self.assertEqual(vms, set(instance_module.rb_lab_vms(number)))
            first, ingress = instance_module.rb_setup_ports(number)
            self.assertEqual(ports, {str(instance_module.rb_api_port(number)), str(first),
                                     str(ingress)})
            self.assertIn(f"instance-{number}", steps)
            with mock.patch.dict(os.environ, {"GYM_INSTANCE": str(number)}):
                os.environ.pop("GYM_RB_LAB_PREFIX", None)
                self.assertEqual(rb_lab_cluster.lab_prefix(), instance_module.rb_lab_prefix(number))
                self.assertEqual(rb_lab_cluster.lab_endpoint(),
                                 f"https://127.0.0.1:{instance_module.rb_api_port(number)}")

    def test_concurrent_labs_share_no_vm_or_port_with_each_other_or_the_k3s_labs(self):
        seen_vms, seen_ports = set(), set()
        for number in (1, 2, 3):
            vms, ports = names_in(self.every_step(GYM_INSTANCE=str(number)))
            self.assertFalse(vms & seen_vms)
            self.assertFalse(ports & seen_ports)
            seen_vms |= vms
            seen_ports |= ports
            k3s = {str(instance_module.api_port(n)) for n in (1, 2, 3)}
            k3s |= {str(instance_module.prometheus_port(n)) for n in (1, 2, 3)}
            self.assertFalse(ports & k3s)
            self.assertFalse(ports & cluster_module.RESERVED_PORTS)
            local = set(range(instance_module.port_base(1),
                              instance_module.port_base(instance_module.MAXIMUM) + 100))
            self.assertFalse({int(p) for p in ports} & local)


class Recorder:
    """A fake `run`: records each argv, and answers every lab.sh call with success."""

    def __init__(self):
        self.calls = []

    def __call__(self, argv, timeout=None):
        self.calls.append(list(argv))
        return subprocess.CompletedProcess(argv, 0, "", "")


class Cluster(unittest.TestCase):
    def setUp(self):
        self.home = Path(tempfile.mkdtemp())
        state = self.home / "instance-1"
        state.mkdir()
        (state / "ca.pem").write_text("CA")
        (state / "lab.env").write_text(
            "RELIABURGER_ENDPOINT=https://127.0.0.1:17117\n"
            f"RELIABURGER_CA_CERT='{state / 'ca.pem'}'\n"
            "RELIABURGER_TOKEN='adm1n-t0ken'\n")
        patcher = mock.patch.dict(os.environ, {"GYM_RB_HOME": str(self.home)})
        patcher.start()
        self.addCleanup(patcher.stop)
        for key in ("GYM_INSTANCE", "GYM_RB_LAB_PREFIX", "GYM_RB_RELISH"):
            os.environ.pop(key, None)

    def started(self, nodes=3):
        self.recorder = Recorder()
        lab = rb_lab_cluster.LinuxLabCluster(Path(tempfile.mkdtemp()), nodes, run=self.recorder)
        with mock.patch.object(lab, "_council_complete", return_value=True):
            lab.start()
        return lab

    def test_every_run_starts_on_a_fresh_cluster_with_the_scenarios_node_count(self):
        lab = self.started(2)
        self.assertEqual(self.recorder.calls[0][1:], ["reset", "--nodes", "2"])
        self.assertEqual(lab.names, ["node-1", "node-2"])

    def test_the_admin_talks_to_the_forwarded_api_with_setups_ca_and_token(self):
        lab = self.started()
        self.assertEqual(lab.admin_token, "adm1n-t0ken")
        self.assertEqual(lab.binaries["relish"], self.home / "bin" / "relish")
        env = lab.base_env()
        self.assertEqual(env["RELIABURGER_ENDPOINT"], "https://127.0.0.1:17117")
        # The CA is copied into the run's directory; the lab's state stays out.
        self.assertEqual(Path(env["RELIABURGER_CA_CERT"]).read_text(), "CA")
        self.assertNotIn(str(self.home), env["RELIABURGER_CA_CERT"])
        self.assertNotIn(str(self.home), env["RELIABURGER_HOME"])

    def test_the_solver_gets_its_own_token_and_never_the_admins(self):
        lab = self.started()
        env = lab.solver_env("s0lver")
        self.assertEqual(env["RELIABURGER_TOKEN"], "s0lver")
        self.assertNotIn("adm1n-t0ken", " ".join(env.values()))

    def test_manifests_get_the_pinned_image(self):
        lab = self.started()
        path = Path(tempfile.mkdtemp()) / "app.toml"
        path.write_text('[app.web]\nimage = "@IMAGE@"\n')
        with mock.patch("scenario.GYM_DIR", path.parent):
            self.assertIn(PINS["GYM_IMAGE"], lab.manifest("app.toml"))

    def test_a_failed_reset_is_a_cluster_error(self):
        lab = rb_lab_cluster.LinuxLabCluster(
            Path(tempfile.mkdtemp()), 1,
            run=lambda argv, timeout=None: subprocess.CompletedProcess(argv, 1, "", "no VMs"))
        with self.assertRaises(cluster_module.ClusterError):
            lab.start()

    def test_the_lab_has_three_nodes_and_injects_no_setup_fault(self):
        with self.assertRaises(cluster_module.ClusterError):
            rb_lab_cluster.LinuxLabCluster(Path(tempfile.mkdtemp()), 4)
        with self.assertRaises(cluster_module.ClusterError):
            self.started().inject({"kind": "council_partition"})


class Choosing(unittest.TestCase):
    BASE = """
id = "probe"
title = "A probe"
nodes = 3
prompt = "Find it."
{extra}
[[setup]]
settle = "1s"

[truth]
app = "web"
fault_kind = "crash_loop"

[score]
checks = ["app"]
"""

    def load(self, extra, **replace):
        text = self.BASE.replace("{extra}", extra)
        for old, new in replace.items():
            text = text.replace(old, new)
        directory = Path(tempfile.mkdtemp())
        path = directory / "probe.toml"
        path.write_text(text)
        return scenario.load(path)

    def test_a_scenario_runs_locally_unless_it_asks_for_the_linux_lab(self):
        self.assertEqual(self.load("").cluster, "local")
        self.assertEqual(self.load('cluster = "linux-lab"').cluster, "linux-lab")
        with self.assertRaises(scenario.ScenarioError):
            self.load('cluster = "cloud"')
        with self.assertRaises(scenario.ScenarioError):
            self.load('cluster = "linux-lab"', **{"nodes = 3": "nodes = 5"})

    def test_add_ons_are_the_k3s_labs_and_cluster_is_reliaburgers(self):
        k8s = 'platform = "k8s"\nported = "nothing"\naddons = ["chaos-mesh", "prometheus"]'
        self.assertEqual(self.load(k8s).addons, ("chaos-mesh", "prometheus"))
        for wrong in ('addons = ["prometheus"]',
                      'platform = "k8s"\nported = "x"\naddons = ["istio"]',
                      'platform = "k8s"\nported = "x"\naddons = ["prometheus", "prometheus"]',
                      'platform = "k8s"\nported = "x"\ncluster = "linux-lab"'):
            with self.assertRaises(scenario.ScenarioError, msg=wrong):
                self.load(wrong)

    def test_no_shipped_scenario_changes_where_it_runs(self):
        for loaded in (*scenario.load_all(), *scenario.load_all(platform="k8s")):
            self.assertEqual((loaded.cluster, loaded.addons), ("local", ()), loaded.id)

    def test_the_pass_builds_the_cluster_the_scenario_chose(self):
        local_pass = gym.LocalPass.__new__(gym.LocalPass)
        local_pass.scratch = Path(tempfile.mkdtemp())
        local_pass.port_base = 29400
        local_pass.binaries = {"relish": "relish", "bun": "bun", "testapp": "testapp"}
        work = Path("out/probe/run-1/cluster")
        with mock.patch.dict(os.environ, {"GYM_RB_HOME": tempfile.mkdtemp()}):
            lab = local_pass.make_cluster(3, work, self.load('cluster = "linux-lab"'))
        self.assertIsInstance(lab, rb_lab_cluster.LinuxLabCluster)
        local = local_pass.make_cluster(3, work, self.load(""))
        self.assertIs(type(local), cluster_module.LocalCluster)


APP = """
[app.web]
image = "@IMAGE@"
command = ["/bin/sh", "-c", "echo web-started; exec httpd -f -p 8080 -h /www"]
port = 8080
replicas = 2
[app.web.health]
path = "/"
interval = 1
timeout = 1
threshold_healthy = 1
[[app.web.config_file]]
path = "/www/index.html"
content = "ok"
"""


@unittest.skipUnless(
    os.environ.get("GYM_LAB_LIVE") == "linux-lab",
    "set GYM_LAB_LIVE=linux-lab, after rb-lab/lab.sh tools and create, to run the Linux lab "
    "for real (docs/testing.md)",
)
class LiveLab(unittest.TestCase):
    def test_a_fresh_runc_cluster_runs_an_app_audits_the_solver_and_takes_a_fault(self):
        work = Path(tempfile.mkdtemp())
        (work / "apps").mkdir()
        (work / "apps" / "web.toml").write_text(APP)
        lab = rb_lab_cluster.LinuxLabCluster(work / "cluster", 3)
        lab.start()
        with mock.patch("scenario.GYM_DIR", work):
            lab.apply("apps/web.toml")
        lab.wait_running("web")
        self.assertEqual({i["node"] for i in lab.instances() if i["app"] == "web"} <= set(lab.names),
                         True)
        token = lab.create_token("gym-solver-live")
        solver = lab.relish(["fault", "delay", "web", "50ms", "--acknowledge"], token=token)
        self.assertNotEqual(solver.returncode, 0, "a read-only token injected a fault")
        self.assertTrue(lab.audit("gym-solver-live"), "the refused fault wasn't audited")
        # Both need runc: a CPU cap on the app's cgroup, and netem on its
        # callers' interfaces. Only the lab's [testing] policy allows them.
        cpu = lab.relish(["fault", "cpu", "web", "40%", "--duration", "1m", "--acknowledge"])
        self.assertEqual(cpu.returncode, 0, cpu.stderr)
        delay = None
        for _ in range(30):
            # The service map learns web's backends a moment after they're healthy.
            delay = lab.relish(["fault", "delay", "web", "50ms", "--duration", "1m",
                                "--acknowledge"])
            if delay.returncode == 0:
                break
            time.sleep(2)
        self.assertEqual(delay.returncode, 0, delay.stderr)
        listed = lab.relish(["fault", "list"])
        self.assertIn("web", listed.stdout, listed.stderr)
        lab.relish(["fault", "clear", "--acknowledge"])
        lab.stop()


if __name__ == "__main__":
    unittest.main()
