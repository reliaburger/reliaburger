#!/usr/bin/env python3
"""Does a Lima VM keep the test suites' ports to itself?

A loop run with --parallel (qualify-v02-loops-local.sh) runs the macOS lanes
beside the VM's. Both sides lease test ports from the same ranges, each in
its own /tmp, so neither sees the other's leases. Lima's built-in fallback
rule forwards every port a guest process binds on loopback to the same port
on the Mac's 127.0.0.1, TCP and UDP. On 28 November a guest test's port,
forwarded that way, held a Mac node's Raft port and another's API port
through their upgrade restarts, and both upgrades reverted. A rule for
loopback binds doesn't cover a guest process that binds every address: on
30 November the VM forwarded eight such binds in 27000-29999 (#2597).

The ranges that must stay in the guest are the leased fixture ports
(TEST_PORTS, 27000-29999) and the ports test Buns hand workloads
(TEST_WORKLOAD_PORTS, 10000-14999), both in tests/support/bun_process.rs.

  limactl list --json VM | lima_forwards.py check

Exits 0 when the VM forwards none of them, 1 with the ports it forwards and
the rule to add on stderr.

The same collision hits any test run on the Mac, not only the loops: on
19 December a throwaway VM made from Lima's stock template took a node's
leased port through a `make test-upgrade` run's restarts (#3080). The Mac's
suites that restart nodes on leased ports warn about every running VM that
forwards them:

  limactl list --json | lima_forwards.py check-running
"""
import json
import sys

# (first, last) inclusive, as Lima's guestPortRange has them.
TEST_RANGES = [(10000, 14999), (27000, 29999)]
PROTOCOLS = ("tcp", "udp")

# The guest addresses a test process binds: loopback, as test Buns do, or
# every address, as a Bun or workload whose config doesn't say does.
BINDS = ("127.0.0.1", "0.0.0.0")

# Two rules, each covering both ranges and the in-process suites' fixed ports
# between them (15000-26999), which the two hosts would share the same way.
# Lima 2.2 stores `guestIP: "0.0.0.0"` with guestIPMustBeZero true, so that
# rule covers wildcard binds only, and a 127.0.0.1 rule covers loopback binds
# only: it takes both.
RULE_YAML = """portForwards:
- guestIP: "127.0.0.1"
  guestPortRange: [10000, 29999]
  proto: any
  ignore: true
- guestIP: "0.0.0.0"
  guestPortRange: [10000, 29999]
  proto: any
  ignore: true"""


def rule_ports(rule):
    """The guest ports a rule matches, or None for a socket rule."""
    if "guestSocket" in rule:
        return None
    if "guestPort" in rule:
        port = int(rule["guestPort"])
        return port, port
    first, last = rule.get("guestPortRange", [1, 65535])
    return int(first), int(last)


def rule_matches(rule, protocol, bind, port):
    """Does Lima apply `rule` to a guest process binding `bind`:`port`?

    A 0.0.0.0 rule matches every bind, unless guestIPMustBeZero limits it to
    wildcard binds. Any other rule matches only a bind on its own address,
    so a 127.0.0.1 rule doesn't match a wildcard bind.
    """
    ports = rule_ports(rule)
    if ports is None or not ports[0] <= port <= ports[1]:
        return False
    proto = str(rule.get("proto", "tcp")).lower()
    if proto not in ("any", protocol):
        return False
    guest_ip = str(rule.get("guestIP", "127.0.0.1"))
    if guest_ip == "0.0.0.0":
        return bind == "0.0.0.0" or not rule.get("guestIPMustBeZero", False)
    return guest_ip == bind


def forwarded(rules, protocol, bind, port):
    """Lima applies the first matching rule, then its fallback, which forwards."""
    for rule in rules:
        if rule_matches(rule, protocol, bind, port):
            return not rule.get("ignore", False)
    return True


def leaks(rules):
    """Every test port the VM forwards to the Mac, as (protocol, bind, first, last)."""
    rules = rules or []
    found = []
    for protocol in PROTOCOLS:
        for bind in BINDS:
            for first, last in TEST_RANGES:
                start = None
                for port in range(first, last + 2):
                    leaking = port <= last and forwarded(rules, protocol, bind, port)
                    if leaking and start is None:
                        start = port
                    elif not leaking and start is not None:
                        found.append((protocol, bind, start, port - 1))
                        start = None
    return found


def report(name, found, consequence):
    """Name the VM, the ports it forwards and the rule that keeps them in."""
    ports = ", ".join(
        f"{protocol} {bind}:{first}-{last}" for protocol, bind, first, last in found
    )
    print(
        f"{name} forwards the test suites' ports to the Mac ({ports}), so "
        f"{consequence}. Add this to the VM's lima.yaml "
        f"(`limactl edit {name}`, or edit ~/.lima/{name}/lima.yaml and restart it):\n"
        f"{RULE_YAML}",
        file=sys.stderr,
    )


def check(stdin):
    """One VM's listing: the loop script's check before a parallel run."""
    try:
        listing = json.loads(stdin.readline())
        name = listing["name"]
        rules = (listing.get("config") or {}).get("portForwards")
    except (ValueError, KeyError, TypeError) as error:
        print(f"cannot read the limactl listing: {error}", file=sys.stderr)
        return 1
    found = leaks(rules)
    if not found:
        return 0
    report(name, found, "its lanes and the Mac's collide on them")
    return 1


def check_running(stdin):
    """Every VM `limactl list --json` lists, one per line: the running ones
    must keep the test ports in the guest.

    A Mac test run's leases mean nothing to a guest, so any running VM that
    forwards them can hold a leased port on the Mac's loopback (#3080).
    """
    leaking = 0
    for line in stdin:
        if not line.strip():
            continue
        try:
            listing = json.loads(line)
            name = listing["name"]
            status = listing.get("status")
            rules = (listing.get("config") or {}).get("portForwards")
        except (ValueError, KeyError, TypeError) as error:
            print(f"cannot read the limactl listing: {error}", file=sys.stderr)
            return 1
        if status != "Running":
            continue
        found = leaks(rules)
        if found:
            leaking += 1
            print("warning: Lima VM ", end="", file=sys.stderr)
            report(
                name,
                found,
                "a test on the Mac can lose a leased port to a guest process "
                "and fail with \"Address already in use\" (#3080)",
            )
    return 1 if leaking else 0


USAGE = """usage: limactl list --json VM | lima_forwards.py check
       limactl list --json | lima_forwards.py check-running"""


def main(argv, stdin=sys.stdin):
    if argv == ["check"]:
        return check(stdin)
    if argv == ["check-running"]:
        return check_running(stdin)
    print(USAGE, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
