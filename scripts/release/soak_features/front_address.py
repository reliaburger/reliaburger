"""The failover ingress address's checks (#2109, the failover address
plan's group 7). The harness's side is sustained/features/front_address.sh.

At setup the harness declares one address, `soak-front`, on the soak VMs'
own segment (Lima's user-v2 network, which carries ARP between the guests
but not to the host), and waits for a node to hold it. Each cycle's slot
then moves it, outside fault windows: on even cycles by hand (`relish
addresses move`, the graceful handover a cordon or a stop makes), on odd
ones by killing the holder's Bun with SIGKILL (a crash, which waits out the
lease). A prober in a guest that doesn't hold the address sends it a plain
HTTP request every 250 ms throughout, and any HTTP answer counts, as for
the cluster's own reachability check. Each move appends one line to
`front_address/moves.txt`:

  EPOCH move kind=move|kill from=NODE to=NODE|- prober=NODE requests=N
      answered=N gap_ms=N|- holders=K ok|fail DETAIL

where gap_ms is the longest time between two answered requests (or from the
prober's start to its first answer, or from its last answer to its end) and
holders the number of nodes with the address on an interface once the move
is over. At every settle and heavy check the harness collects:

  front-address.json          GET /v1/addresses from a node that's up
  front-address-holders.txt   one line per node that's up: `NODE yes|no`,
                              whether the address is on one of its
                              interfaces

It proves, for the features page's "Failover ingress address" row:

  Moves     the address answers again within MOVE_BUDGET_MS after a move by
            hand and within KILL_BUDGET_MS after its holder's Bun is killed
            (the QEMU trio's budgets), with one node holding it after
  Holders   outside fault windows the council names a holder, no other
            device answers for it, and never, fault or not, do two nodes
            have it on an interface at once

New in 0.4.0, so it's on probation (maintainer decision, 5 December 2026):
a failure is recorded and the run doesn't fail on it.

Run as a script, it's the harness's helper, and the staged install's
(scripts/release/staged/40-front-address.sh): `pick` chooses the address,
`probe` sums up a prober's output, and `holder` and `declared` read a
listing (see main)."""
import argparse
import ipaddress
import json
import re
import sys
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import sustained_check  # noqa: E402

PROBATION = True

# The product's own `relish wtf` findings about the address (address-unheld,
# address-conflict, address-intruder, address-unreachable) are this lane's:
# sustained_check takes them out of the report the soak gates on and hands
# them to wtf_findings below, so on probation they're warnings.
WTF_RESOURCES = ("address.soak-front",)

# The address's name in the cluster.
NAME = "soak-front"
# The host part the address takes in its segment, counted from the
# segment's start; the next one up if a node has it. Lima's user-v2 hands
# out addresses from the bottom of its /24.
HOST_OFFSET = 200
# A graceful handover takes 2 to 3 s and a crash about 9 s (manual 03, "An
# address that moves"); these are failover-trio.sh's budgets.
MOVE_BUDGET_MS = 10_000
KILL_BUDGET_MS = 15_000

MOVE = re.compile(
    r"(\d+) move kind=(move|kill) from=(\S+) to=(\S+) prober=(\S+) requests=(\d+) answered=(\d+) "
    r"gap_ms=(\S+) holders=(\d+) (ok|fail) (.*)$")


def pick(interfaces, declared=()):
    """The address for `soak-front` and its prefix, `A.B.C.D/P`, on the
    segment of the first of `interfaces` (each a node's `ADDRESS/PREFIX`,
    blank for a node whose guest didn't answer), HOST_OFFSET hosts into it
    and clear of every node's own address and every address in `declared`
    (the staged install's, say, if it was never removed)."""
    networks = [ipaddress.ip_interface(text) for text in interfaces if text.strip()]
    if not networks:
        raise ValueError("no node address to put the failover address beside")
    segment = networks[0].network
    taken = {interface.ip for interface in networks}
    taken |= {ipaddress.ip_interface(text).ip for text in declared}
    for offset in range(HOST_OFFSET, segment.num_addresses - 1):
        candidate = segment.network_address + offset
        if candidate not in taken:
            return f"{candidate}/{segment.prefixlen}"
    raise ValueError(f"{segment} has no room for a failover address past host {HOST_OFFSET}")


def probe(text):
    """A guest prober's lines (`EPOCH_MS HTTP_CODE`, 000 for no answer)
    summed up as (requests, answered, longest gap in ms or None when nothing
    answered)."""
    samples = []
    for line in (text or "").splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0].isdigit() and re.fullmatch(r"\d{3}", parts[1]):
            samples.append((int(parts[0]), parts[1] != "000"))
    answered = [at for at, ok in samples if ok]
    if not answered:
        return len(samples), 0, None
    edges = [samples[0][0]] + answered + [samples[-1][0]]
    gap = max(later - earlier for earlier, later in zip(edges, edges[1:]))
    return len(samples), len(answered), gap


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def judge_moves(state, text):
    """Each move the harness recorded, once."""
    found = []
    seen = state.setdefault("moves_seen", [])
    for line in (text or "").splitlines():
        match = MOVE.match(line.strip())
        if not match:
            continue
        at, kind, old, new, prober, _requests, answered, gap, holders, verdict, detail = match.groups()
        key = f"{at}|{kind}"
        if key in seen:
            continue
        seen.append(key)
        budget = MOVE_BUDGET_MS if kind == "move" else KILL_BUDGET_MS
        in_budget = gap.isdigit() and int(gap) <= budget
        if verdict == "ok" and in_budget and holders == "1" and int(answered) > 0:
            bump(state, f"{kind}_ok")
            state[f"{kind}_gap_max"] = max(state.get(f"{kind}_gap_max", 0), int(gap))
            continue
        bump(state, f"{kind}_failed")
        found.append(sustained_check.finding(
            "front-address-move", "fail",
            f"{kind} from {old} to {new}, probed from {prober}: longest gap {gap} ms (budget {budget}), "
            f"{answered} answered, {holders} holders after: {detail}", old))
    return found


def judge_listing(state, listing, fault_window):
    """The council names a holder outside fault windows, and no device other
    than the holder answers for the address."""
    found = []
    entries = listing.get("addresses") if isinstance(listing, dict) else None
    entry = next((item for item in entries or () if item.get("name") == NAME), None)
    if entry is None:
        return found
    bump(state, "listing_reads")
    if fault_window:
        return found
    if not entry.get("holder"):
        bump(state, "unheld_reads")
        found.append(sustained_check.finding(
            "front-address-holder", "fail", f"{NAME} has no holder: {entry.get('unheld') or 'no reason given'}"))
    for intruder in entry.get("intruders") or ():
        bump(state, "intruders")
        found.append(sustained_check.finding(
            "front-address-holder", "fail",
            f"{intruder.get('mac', '?')} answers for {NAME}, which {entry.get('holder')} holds",
            intruder.get("seen_by")))
    return found


def judge_holders(state, text):
    """Never two nodes with the address on an interface, faults or not."""
    holders = [line.split()[0] for line in (text or "").splitlines()
               if len(line.split()) == 2 and line.split()[1] == "yes"]
    if not (text or "").strip():
        return []
    bump(state, "interface_reads")
    if len(holders) <= 1:
        return []
    bump(state, "double_holders")
    return [sustained_check.finding(
        "front-address-holder", "fail", f"{NAME} is on an interface of {len(holders)} nodes: {', '.join(holders)}")]


def wtf_findings(state, entries, now, fault_window):
    """The product's findings about soak-front, held to the core's limits:
    critical for five minutes, a warning for ten, and nothing inside a
    fault window."""
    found = sustained_check.wtf_findings(state.setdefault("wtf", {}), entries, now, fault_window)
    return [dict(item, check="front-address-wtf") for item in found]


def findings(state, snapshot, now, fault_window):
    found = judge_moves(state, sustained_check.read(snapshot, "front-address-moves.txt"))
    found += judge_listing(state, sustained_check.read_json(snapshot, "front-address.json"), fault_window)
    found += judge_holders(state, sustained_check.read(snapshot, "front-address-holders.txt"))
    return found


def moves_owed(metadata):
    """Moves of each kind a run owes: half the cycles that try that kind,
    which is every other cycle."""
    if metadata.get("tier") == "final":
        cycles = 8
    elif metadata.get("schedule") == "compressed":
        cycles = 4
    else:
        cycles = max(int(metadata.get("duration_target") or 0) // 3600, 1)
    return max(cycles // 4, 1)


def required(metadata):
    owed = moves_owed(metadata)
    return {"feature:front_address:move": owed, "feature:front_address:kill": owed}


def gates(state, metadata, elapsed):
    owed = moves_owed(metadata)
    get = state.get

    def row(check, observed, required_text, passed):
        return dict(feature="Failover ingress address", check=check, observed=observed,
                    required=required_text, verdict="PASS" if passed else "FAIL")

    return [
        row("answers again after a move by hand and after its holder's Bun is killed",
            f"{get('move_ok', 0)} moves by hand (longest gap {get('move_gap_max', '-')} ms), "
            f"{get('kill_ok', 0)} after a kill (longest {get('kill_gap_max', '-')} ms); "
            f"{get('move_failed', 0) + get('kill_failed', 0)} failed",
            f"≥ {owed} of each, gaps ≤ {MOVE_BUDGET_MS // 1000} s and ≤ {KILL_BUDGET_MS // 1000} s, 0 failed",
            get("move_ok", 0) >= owed and get("kill_ok", 0) >= owed
            and not get("move_failed") and not get("kill_failed")),
        row("one holder outside faults, never two nodes with the address",
            f"{get('listing_reads', 0)} listings, {get('unheld_reads', 0)} unheld, {get('intruders', 0)} intruders; "
            f"{get('interface_reads', 0)} interface reads, {get('double_holders', 0)} with two nodes",
            "≥ 3 listings, 0 unheld, 0 intruders, 0 with two nodes",
            get("listing_reads", 0) >= 3 and not get("unheld_reads") and not get("intruders")
            and not get("double_holders")),
    ]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    command = commands.add_parser("pick", help="the address to declare, beside the nodes' own")
    command.add_argument("interfaces", nargs="+", help="each node's ADDRESS/PREFIX")
    command.add_argument("--listing", help="a GET /v1/addresses answer whose addresses are taken")
    command = commands.add_parser("probe", help="`REQUESTS ANSWERED GAP_MS` for a prober's output")
    command.add_argument("file")
    for name, text in (("holder", "the address's holder in a GET /v1/addresses answer, or nothing"),
                       ("declared", "exit 0 when the address is in a GET /v1/addresses answer")):
        command = commands.add_parser(name, help=text)
        command.add_argument("file")
        command.add_argument("--name", default=NAME)
    arguments = parser.parse_args(argv)
    if arguments.command == "pick":
        try:
            print(pick(arguments.interfaces, declared_networks(arguments.listing)))
        except ValueError as error:
            print(f"front_address.py: {error}", file=sys.stderr)
            return 1
    elif arguments.command == "probe":
        requests, answered, gap = probe(Path(arguments.file).read_text(errors="replace"))
        print(requests, answered, "-" if gap is None else gap)
    else:
        entry = listed(arguments.file, arguments.name)
        if arguments.command == "declared":
            return 0 if entry is not None else 1
        print((entry or {}).get("holder") or "")
    return 0


def declared_networks(path):
    """Every address in the GET /v1/addresses answer at PATH, or none."""
    if not path:
        return []
    try:
        listing = json.loads(Path(path).read_text())
    except (OSError, ValueError):
        return []
    entries = listing.get("addresses") if isinstance(listing, dict) else None
    return [item["network"] for item in entries or () if isinstance(item.get("network"), str)]


def listed(path, name):
    """The entry for address NAME in the GET /v1/addresses answer at PATH,
    or None when it isn't there (or the file isn't an answer)."""
    try:
        listing = json.loads(Path(path).read_text())
    except (OSError, ValueError):
        return None
    entries = listing.get("addresses") if isinstance(listing, dict) else None
    return next((item for item in entries or () if item.get("name") == name), None)


if __name__ == "__main__":
    sys.exit(main())
