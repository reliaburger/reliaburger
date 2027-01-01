"""The soak's secrets feature: the checker's side (the soak coverage plan's
chunk C, #2646). The harness's side is sustained/features/secrets.sh, which
says what each file means.

Three Beta rows ride on it:

- Secrets encrypted to their namespace's key (the row's old name says "the
  cluster key"; `default` shared it up to 0.4.3): every heavy check reads the digest
  of each instance's decrypted `SOAK_SECRET` and compares it with the digest
  the harness expects; at the end the plaintext appears nowhere in the
  evidence, in Bun's journal or in the nodes' log exports.
- Secret key rotation and a key per namespace: once a tier `default`'s key
  (the `cluster` scope here) and the soak-secret namespace's key are rotated, finalised too early
  (refused, naming the app), re-encrypted, rolled and finalised.
- Secrets from an exec provider: the same reads check `SOAK_PROVIDED`, which
  a provider on each node answers from a root-only file, after every start,
  power-offs included.

Only digests ever reach the evidence. The plaintexts stay in the isolated
home, outside it, so the final scan can look for them.

Run as a script, it's the harness's helper: `verify DIR` says whether a
read of every instance shows the expected values at the expected
generation, and `scan EVIDENCE VALUES` looks for the plaintexts in the
evidence directory."""
import argparse
import gzip
import json
from pathlib import Path
import re
import sys

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import sustained_check  # noqa: E402

# Every check here is new in 0.4.0's gate (maintainer decision, 5 December 2026).
PROBATION = True

# How long an updated value may take to reach every instance: the apply and
# a rolling restart of four busybox instances. sustained/features/secrets.sh
# waits this long (secrets_update_bound), and a test keeps the two equal.
UPDATE_BOUND = 300

# One read of every node's instance every 20 minutes at the least; heavy
# checks run every 5, so this allows for checks a fault or a cut forward
# leaves unread.
READ_INTERVAL = 1200

NODE_FILE = re.compile(r"^secrets-node-(.+)\.(json|err)$")
ITEMS = ("rotate-cluster", "rotate-namespace", "isolation", "update")


def item(what):
    return f"feature:secrets:{what}"


def parse_output(text):
    """The `key value` lines the read command prints, as a dict."""
    fields = {}
    for line in (text or "").splitlines():
        key, _, value = line.partition(" ")
        if key:
            fields[key] = value.strip()
    return fields


def parse_read(text):
    """One exec answer: (fields, None) for a read, (None, why) otherwise."""
    try:
        answer = json.loads(text)
    except (json.JSONDecodeError, TypeError):
        return None, "the exec answer is not JSON"
    if not isinstance(answer, dict):
        return None, "the exec answer is not an object"
    if answer.get("exit_code") != 0:
        return None, f"the read exited {answer.get('exit_code')!r}"
    fields = parse_output(answer.get("output"))
    if "enc" not in fields or "boot" not in fields:
        return None, "the read printed no digest"
    return fields, None


def reads(directory):
    """Each target's read in DIRECTORY, as (target, kind, fields, problem):
    kind is node or namespace; fields is None when the read failed, and
    problem is then why, or "down" for a node the harness knew was off."""
    directory = Path(directory)
    found = {}
    for path in sorted(directory.glob("secrets-*")):
        match = NODE_FILE.match(path.name)
        if match:
            key = ("node", match.group(1))
        elif path.name in ("secrets-namespace.json", "secrets-namespace.err"):
            key = ("namespace", "soak-secret/soak-secret-ns")
        else:
            continue
        if path.suffix == ".json":
            found[key] = parse_read(path.read_text())
        else:
            found.setdefault(key, (None, path.read_text().strip() or "no answer"))
    return [(target, kind, fields, problem) for (kind, target), (fields, problem) in sorted(found.items())]


def mismatches(kind, fields, expected):
    """What in one read isn't what the harness expects, as sentences."""
    wrong = []
    checks = [("enc", "SOAK_SECRET", "namespace" if kind == "namespace" else "enc")]
    if kind == "node":
        checks.append(("provider", "SOAK_PROVIDED", "provider"))
    for field, variable, key in checks:
        allowed = expected.get(key) or []
        if fields.get(field) not in allowed:
            wrong.append(f"{variable} digest {str(fields.get(field))[:12]}… is not the expected "
                         + " or ".join(digest[:12] + "…" for digest in allowed))
    return wrong


def findings(state, snapshot, now, fault_window):
    expected = sustained_check.read_json(snapshot, "secrets-expected.json")
    found = reads(snapshot)
    if not found:
        return []
    if expected is None:
        return [sustained_check.finding("secrets-setup", "info" if fault_window else "fail",
                                        "no expected digests: the secrets setup never finished")]
    result = []
    for target, kind, fields, problem in found:
        if fields is None:
            if problem == "down":
                continue
            state["unreadable"] = state.get("unreadable", 0) + 1
            result.append(sustained_check.finding("secrets-read", "info" if fault_window else "fail",
                                                  f"could not read the secret values: {problem}", target))
            continue
        wrong = mismatches(kind, fields, expected)
        state["reads"] = state.get("reads", 0) + 1
        if any(line.startswith("SOAK_SECRET ") for line in wrong):
            state["mismatches"] = state.get("mismatches", 0) + 1
        if kind == "node":
            state["provider_reads"] = state.get("provider_reads", 0) + 1
            if any(line.startswith("SOAK_PROVIDED ") for line in wrong):
                state["provider_mismatches"] = state.get("provider_mismatches", 0) + 1
            else:
                boots = state.setdefault("boots", {}).setdefault(target, [])
                if fields["boot"] not in boots:
                    boots.append(fields["boot"])
        # A wrong value is wrong whatever the cluster is going through.
        result += [sustained_check.finding("secrets-value", "fail", line, target) for line in wrong]
    return result


def required(metadata):
    updates = 6 if metadata.get("tier") == "final" else 3
    return {item("rotate-cluster"): 1, item("rotate-namespace"): 1, item("isolation"): 1, item("update"): updates}


def updates(metadata):
    """The cycle slots' value updates, from the metadata the harness appends."""
    result = []
    for entry in metadata.get("secrets_updates") or []:
        try:
            result.append(json.loads(entry) if isinstance(entry, str) else dict(entry))
        except (json.JSONDecodeError, TypeError, ValueError):
            result.append({"ok": False, "detail": "unreadable entry"})
    return result


def leak_count(scan):
    leaks = len(scan.get("leaks") or [])
    for counts in (scan.get("guest") or {}).values():
        leaks += sum(value for value in counts.values() if isinstance(value, int) and value > 0)
        leaks += sum(1 for value in counts.values() if not isinstance(value, int))
    return leaks


def gates(state, metadata, elapsed):
    rows = []
    floor = max(3, 3 * int(elapsed // READ_INTERVAL))
    reads_done, wrong = state.get("reads", 0), state.get("mismatches", 0)
    scan = metadata.get("secrets_leak_scan")
    if isinstance(scan, dict):
        leaks = leak_count(scan)
        leak_text = f"{leaks} leaks in {scan.get('files', 0)} files"
    else:
        leaks, leak_text = None, "leak scan not run"
    rows.append(dict(feature="Secrets", check="decrypted in every instance; plaintext nowhere in the evidence",
                     observed=f"{reads_done} reads, {wrong} mismatches, {leak_text}",
                     required=f"≥ {floor} reads, 0 mismatches, 0 leaks",
                     verdict="PASS" if reads_done >= floor and wrong == 0 and leaks == 0 else "FAIL"))

    done = updates(metadata)
    passed = [entry for entry in done if entry.get("ok")]
    # An update whose slot ran out of time before the bound proves nothing
    # about the bound: it's counted apart, and only a pass counts towards it.
    gave_up = sum(1 for entry in done if not entry.get("ok") and entry.get("gave_up"))
    failed = len(done) - len(passed) - gave_up
    slowest = max((entry.get("seconds", 0) for entry in passed), default=0)
    need = required(metadata)[item("update")]
    rows.append(dict(feature="Secrets", check=f"an updated value reaches every instance within {UPDATE_BOUND} s",
                     observed=f"{len(passed)} updates, {failed} failed, slowest {slowest} s"
                              + (f", {gave_up} gave up when the slot ran out of time" if gave_up else ""),
                     required=f"≥ {need}, 0 failed",
                     verdict="PASS" if len(passed) >= need and failed == 0 and slowest <= UPDATE_BOUND else "FAIL"))

    isolation = metadata.get("secrets_isolation")
    checks = isolation.get("checks", {}) if isinstance(isolation, dict) else {}
    refused = sum(1 for value in checks.values() if value is True)
    # A probe that never got an answer either way (its thief refused for
    # room, its token's exec a 404) is inconclusive, and the hook tries again.
    inconclusive = [name for name, value in checks.items() if value == "inconclusive"]
    observed = f"{refused} of {len(checks)} refused" if checks else "not run"
    if inconclusive:
        observed += f", {len(inconclusive)} inconclusive ({'; '.join(sorted(inconclusive))})"
    rows.append(dict(feature="Secrets", check="never readable in another namespace or without the right scope",
                     observed=observed,
                     required="4 of 4", verdict="PASS" if refused == 4 and len(checks) == 4 else "FAIL"))

    rotation = metadata.get("secrets_rotation")
    scopes = rotation if isinstance(rotation, dict) else {}
    rotated = sum(1 for scope in ("cluster", "namespace") if all_steps(scopes.get(scope)))
    rows.append(dict(feature="Secret key rotation", check="cluster and namespace keys rotated and finalised",
                     observed=f"{rotated} of 2" + ("" if scopes else " (not run)"), required="2",
                     verdict="PASS" if rotated == 2 else "FAIL"))

    provider_reads = state.get("provider_reads", 0)
    provider_wrong = state.get("provider_mismatches", 0)
    boots = state.get("boots", {})
    rebooted = sum(1 for seen in boots.values() if len(seen) >= 2)
    # The fast and final tiers turn every VM off once (special:all-off).
    want_reboots = metadata.get("tier") in ("fast", "final")
    observed = f"{provider_reads} reads, {provider_wrong} mismatches, {rebooted} of {max(len(boots), 3)} nodes read after a reboot"
    passed = provider_reads >= floor and provider_wrong == 0 and (not want_reboots or (rebooted >= 3 and rebooted == len(boots)))
    rows.append(dict(feature="Exec provider", check="provider value in every instance after every start",
                     observed=observed,
                     required=f"≥ {floor} reads, 0 mismatches" + (", 3 of 3" if want_reboots else ""),
                     verdict="PASS" if passed else "FAIL"))
    return rows


ROTATION_STEPS = ("rotated", "early_finalise_refused", "intact_after_reencrypt", "finalised", "intact_after_finalise")


def all_steps(scope):
    return isinstance(scope, dict) and all(scope.get(step) is True for step in ROTATION_STEPS)


# --- the harness's helpers ------------------------------------------------------------


def verify(directory):
    """None when every instance read in DIRECTORY shows the expected values at
    the expected generation, else why not."""
    expected = sustained_check.read_json(directory, "secrets-expected.json")
    if expected is None:
        return "no secrets-expected.json"
    found = reads(directory)
    if not any(kind == "namespace" for _, kind, _, _ in found):
        return "the namespace app was not read"
    if not any(kind == "node" and problem != "down" for _, kind, _, problem in found):
        return "no node's instance was read"
    for target, kind, fields, problem in found:
        if problem == "down":
            continue
        if fields is None:
            return f"{target}: {problem}"
        wrong = mismatches(kind, fields, expected)
        if wrong:
            return f"{target}: {wrong[0]}"
        if fields.get("generation") != str(expected.get("generation")):
            return f"{target}: generation {fields.get('generation')}, not {expected.get('generation')} yet"
    return None


CHUNK = 16 * 1024 * 1024


def scan(evidence, values):
    """Look for every value in every file under EVIDENCE, gzip files
    decompressed. Answers with the files read and the ones holding a value,
    by relative path and never with the value."""
    pattern = re.compile(b"|".join(re.escape(value) for value in sorted(values, key=len, reverse=True)))
    keep = max(len(value) for value in values) - 1
    files, size, leaks = 0, 0, []
    for path in sorted(Path(evidence).rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        files += 1
        try:
            opener = gzip.open if path.suffix == ".gz" else open
            hit = False
            with opener(path, "rb") as stream:
                tail = b""
                while True:
                    block = stream.read(CHUNK)
                    if not block:
                        break
                    size += len(block)
                    if pattern.search(tail + block):
                        hit = True
                        break
                    tail = (tail + block)[-keep:] if keep > 0 else b""
        except (OSError, EOFError, gzip.BadGzipFile):
            # A truncated gzip is read as far as it goes; read it raw as well.
            hit = pattern.search(path.read_bytes()) is not None
        if hit:
            leaks.append(str(path.relative_to(evidence)))
    return dict(files=files, bytes=size, leaks=leaks)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    check = commands.add_parser("verify", help="exit 0 when every read in DIR shows the expected values")
    check.add_argument("directory")
    look = commands.add_parser("scan", help="print, as JSON, which files under EVIDENCE hold a value from VALUES")
    look.add_argument("evidence")
    look.add_argument("values", help="a file with one plaintext a line, kept outside EVIDENCE")
    arguments = parser.parse_args(argv)
    if arguments.command == "verify":
        problem = verify(arguments.directory)
        if problem:
            print(problem)
            return 1
        print("ok")
        return 0
    values = [line.encode() for line in Path(arguments.values).read_text().splitlines() if line.strip()]
    if not values:
        print("no values to look for", file=sys.stderr)
        return 2
    print(json.dumps(scan(arguments.evidence, values), sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
