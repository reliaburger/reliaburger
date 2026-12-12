"""The Reliaburger Linux lab as a gym cluster (#1679, design 2).

`LinuxLabCluster` is a `cluster.LocalCluster` whose nodes are the lab's three
Lima VMs running Bun on runc, not processes on this host: a scenario with
`cluster = "linux-lab"` runs on it, for what the process runtime can't do
(network and CPU faults, cgroup limits). `start()` runs `rb-lab/lab.sh reset`,
which builds a fresh cluster with `relish setup --ssh`, as the k3s side
reinstalls k3s every run; everything after that is the local cluster's code
talking to node 1's API through the one port the lab forwards, with the CA
and admin token setup made. `stop()` leaves the cluster for the next reset to
remove.

The admin's `relish` is the lab's (the published release `lab.sh tools`
fetched, which matches the nodes); the solver's is whatever the pass gives
it. `GYM_INSTANCE` picks one of several labs on the host (instance.py) and
`GYM_RB_HOME` where their state lives, as for lab.sh.

Every lab.sh call goes through `run`, so the portable tests replace it with a
recording fake.
"""
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import ssl
import subprocess
import urllib.request

from cluster import ClusterError, LocalCluster, write_release
import instance as instance_module
import k8s_cluster

GYM_DIR = Path(__file__).resolve().parent
LAB = GYM_DIR / "rb-lab" / "lab.sh"
# Setup names the machines it reaches over SSH node-1, node-2 and so on.
NODE_PREFIX = "node-"
_PREFIX = re.compile(r"^[a-z][a-z0-9-]*$")
RESET_TIMEOUT = 900


def lab_instance():
    try:
        return instance_module.current()
    except ValueError as error:
        raise ClusterError(f"refusing GYM_INSTANCE: {error}") from error


def rb_home():
    """Where the labs keep their state and tools: GYM_RB_HOME, as lab.sh."""
    return Path(os.environ.get("GYM_RB_HOME") or Path.home() / "github" / "rb-wt" / "gym-rb")


def state_dir():
    """The instance's state: setup's home, the ssh wrapper and lab.env."""
    return rb_home() / f"instance-{lab_instance()}"


def lab_relish():
    """The relish lab.sh runs setup with: GYM_RB_RELISH, else the one `tools` fetched."""
    return Path(os.environ.get("GYM_RB_RELISH") or rb_home() / "bin" / "relish")


def lab_prefix():
    """The lab's VM prefix: GYM_RB_LAB_PREFIX, else the instance's (gymrb for the default)."""
    prefix = os.environ.get("GYM_RB_LAB_PREFIX") or instance_module.rb_lab_prefix(lab_instance())
    if not _PREFIX.match(prefix) or prefix.startswith("reliaburger") or len(prefix) > 24:
        raise ClusterError(f"refusing GYM_RB_LAB_PREFIX={prefix!r}: use lowercase letters, "
                           "digits and dashes, starting with a letter, 24 at most")
    return prefix


def lab_endpoint():
    return f"https://127.0.0.1:{instance_module.rb_api_port(lab_instance())}"


def read_lab_env(path):
    """lab.env's KEY=VALUE lines (values shell-quoted), as a dict."""
    found = {}
    for line in Path(path).read_text().splitlines():
        key, _, value = line.partition("=")
        if key:
            found[key.strip()] = " ".join(shlex.split(value))
    return found


def _run(argv, timeout=RESET_TIMEOUT):
    return subprocess.run(argv, capture_output=True, text=True, timeout=timeout, check=False)


class LinuxLabCluster(LocalCluster):
    """One run's cluster on the Reliaburger Linux lab; see the module docstring."""

    def __init__(self, work_dir, nodes, run=_run, lab=LAB, relish=None, versions=None):
        if not 1 <= nodes <= 3:
            raise ClusterError(f"the Linux lab has 3 nodes, not {nodes}")
        self.work_dir = Path(work_dir)
        self.nodes = nodes
        self.names = [f"{NODE_PREFIX}{index + 1}" for index in range(nodes)]
        self.binaries = {"relish": Path(relish) if relish else lab_relish()}
        self.processes = {}
        self.known_facts = {}
        self.admin_token = None
        self.run = run
        self.lab = Path(lab)
        self.endpoint = lab_endpoint()
        self.ca_cert = None
        pins = versions or k8s_cluster.read_versions()
        # gym-shop by the bare name the lab's reset pushed it into Pickle as.
        self.substitutions = {"@IMAGE@": pins["GYM_IMAGE"],
                              "@SHOP_IMAGE@": pins.get("GYM_SHOP_IMAGE", "@SHOP_IMAGE@")}

    def start(self):
        (self.work_dir / "home").mkdir(parents=True, exist_ok=True)
        done = self.run([str(self.lab), "reset", "--nodes", str(self.nodes)])
        if done.returncode != 0:
            raise ClusterError(f"rb-lab/lab.sh reset failed: {(done.stderr or done.stdout).strip()[-2000:]}")
        values = read_lab_env(state_dir() / "lab.env")
        # The CA goes in the run's own directory: the solver's environment
        # names it, and nothing else of the lab's state.
        self.ca_cert = self.work_dir / "ca.crt"
        shutil.copyfile(values["RELIABURGER_CA_CERT"], self.ca_cert)
        self.admin_token = values["RELIABURGER_TOKEN"]
        self._wait("a leader and the full council", self._council_complete)

    def api(self, name):
        """Node 1's API: the one the lab forwards, whichever node is asked for."""
        return self.endpoint

    def base_env(self):
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("RELIABURGER_")}
        env["RELIABURGER_HOME"] = str(self.work_dir / "home")
        env["RELIABURGER_ENDPOINT"] = self.endpoint
        if self.ca_cert:
            env["RELIABURGER_CA_CERT"] = str(self.ca_cert)
        return env

    def _healthy(self, name):
        return self.council() is not None

    def inject(self, fault):
        # The partition scenarios stay on local clusters; the lab's faults
        # are the solver's own, in its sandbox (design 2).
        raise ClusterError(f"the Linux lab doesn't inject setup faults ({fault.get('kind')!r}) yet")

    def write_release(self, directory, kind):
        context = ssl.create_default_context(cafile=str(self.ca_cert))
        with urllib.request.urlopen(f"{self.endpoint}/v1/version", timeout=10,
                                    context=context) as reply:
            running = json.loads(reply.read())
        return write_release(directory, kind, running["version"], running["platform"])

    def versions(self):
        return self.run([str(self.lab), "versions"]).stdout.strip()

    def stop(self):
        """Nothing to stop here: the next reset removes the cluster from every VM."""
