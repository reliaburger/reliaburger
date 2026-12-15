"""Which platform instance a pass runs on, so several passes can share a host.

A benchmark pass owns its platform while it runs: on Reliaburger a block of
loopback ports for its throwaway clusters, on Kubernetes the k3s lab's three
Lima VMs and the host port their API server is forwarded to. Two passes on
one host would fight over all of that, so each takes an instance number,
from `gym.py run|bench --instance N` or `GYM_INSTANCE`, and everything it
owns is named from it. `k8s/lab.sh` derives the same names in shell, and a
test checks the two agree.

Instance 1, the default, is what the gym always used: ports from 29400, the
VMs gymk8s-1 to -3, the API server on 16443. Instance N (2 to MAXIMUM) moves
the port block up by PORT_STRIDE, names its VMs gymk8s-N-1 to -3, forwards
its API server to 16443 + N - 1 and builds a planted `relish` in a target
directory of its own. An explicit `--port-base`, `GYM_LAB_PREFIX` or
`--plant-target-dir` still wins over the derived one.

The k3s lab's Prometheus (reset --prometheus) is forwarded to 19090 + N - 1.
The Reliaburger Linux lab (`rb-lab/lab.sh`) is named the same way: VMs
gymrb-1 to -3 (gymrb-N-1 to -3), node 1's API on 17117 + N - 1, setup's
tunnels from 26100 + 10 * (N - 1), and its state in
$GYM_RB_HOME/instance-N; `GYM_RB_LAB_PREFIX` renames its VMs.
"""
import os

ENVIRONMENT = "GYM_INSTANCE"
DEFAULT = 1
# One digit keeps lab.sh's check a shell pattern and every derived name short.
MAXIMUM = 9
PORT_BASE = 29400
# Room for the largest cluster (five nodes: 22 ports) with plenty to spare.
PORT_STRIDE = 100
LAB_PREFIX = "gymk8s"
API_PORT = 16443
PROMETHEUS_PORT = 19090
RB_LAB_PREFIX = "gymrb"
RB_API_PORT = 17117
RB_SETUP_PORT = 26100
RB_SETUP_STRIDE = 10


def parse(text):
    """An instance number from text: 1 to MAXIMUM, else ValueError."""
    text = str(text).strip()
    if not text.isdigit() or not DEFAULT <= int(text) <= MAXIMUM:
        raise ValueError(f"instance {text!r}: use a number from {DEFAULT} to {MAXIMUM}")
    return int(text)


def current(env=None):
    """The instance GYM_INSTANCE names, or DEFAULT when it's unset or empty."""
    text = (os.environ if env is None else env).get(ENVIRONMENT) or str(DEFAULT)
    return parse(text)


def port_base(instance):
    """The first port of the instance's block for its Reliaburger clusters."""
    return PORT_BASE + (instance - 1) * PORT_STRIDE


def lab_prefix(instance):
    """The prefix of the instance's lab VMs: gymk8s, then gymk8s-2 and on."""
    return LAB_PREFIX if instance == DEFAULT else f"{LAB_PREFIX}-{instance}"


def lab_vms(instance, prefix=None):
    """The instance's three lab VMs."""
    prefix = prefix or lab_prefix(instance)
    return [f"{prefix}-{index}" for index in (1, 2, 3)]


def api_port(instance):
    """The host port the instance's k3s API server is forwarded to."""
    return API_PORT + instance - 1


def prometheus_port(instance):
    """The host port the instance's k3s Prometheus is forwarded to."""
    return PROMETHEUS_PORT + instance - 1


def rb_lab_prefix(instance):
    """The prefix of the instance's Reliaburger lab VMs: gymrb, then gymrb-2 and on."""
    return RB_LAB_PREFIX if instance == DEFAULT else f"{RB_LAB_PREFIX}-{instance}"


def rb_lab_vms(instance, prefix=None):
    """The instance's three Reliaburger lab VMs."""
    prefix = prefix or rb_lab_prefix(instance)
    return [f"{prefix}-{index}" for index in (1, 2, 3)]


def rb_api_port(instance):
    """The host port the instance's Reliaburger lab forwards node 1's API to."""
    return RB_API_PORT + instance - 1


def rb_setup_ports(instance):
    """The first port `relish setup` tunnels through, and its ingress port."""
    first = RB_SETUP_PORT + (instance - 1) * RB_SETUP_STRIDE
    return first, first + 8


def plant_target_dir(base, instance):
    """The cargo target directory for a planted build: one per instance, since
    each pass copies `debug/relish` out after its build and another pass's
    build would replace it in between."""
    base = str(base).rstrip("/")
    return f"{base}-planted" if instance == DEFAULT else f"{base}-planted-{instance}"
