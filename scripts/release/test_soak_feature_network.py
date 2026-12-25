"""The soak's network feature (the soak coverage plan's chunk B, #2646):
namespace isolation with allow_from, an egress allowlist and workload mTLS.

The checker's side (soak_features/network.py) is judged on snapshots built
here. The workloads' own scripts (sustained/features/network.toml) run on
this host: the probes with stand-ins for busybox's wget, ip and httpd, and
the mTLS pair against a throwaway PKI shaped like the cluster's (a root, a
Workload CA, leaves with a SPIFFE URI SAN)."""
import contextlib
import importlib.util
import json
import queue
import re
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import tomllib
import unittest

import leased_ports
import sustained_check as checker
from test_soak_feature_layer import bash, define, shell_functions

RELEASE = Path(__file__).resolve().parent
FEATURE_TOML = RELEASE / "sustained" / "features" / "network.toml"
FEATURE_SH = RELEASE / "sustained" / "features" / "network.sh"
NOW = 1_790_000_000
# Container addresses on the three nodes' /23s.
ADDRESSES = ["10.0.2.5", "10.0.4.7", "10.0.7.9"]


def load_module():
    spec = importlib.util.spec_from_file_location("network_feature", RELEASE / "soak_features" / "network.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


network = load_module()


def apps():
    return tomllib.loads(FEATURE_TOML.read_text())["app"]


def net_line(run, seq, ts, address, verdict):
    return f"[soak-callers__soak-net-allowed-0] SOAKNET {run} {seq} {ts} {address} {verdict}"


def egress_line(run, seq, ts, listed="ok", port="eperm", outside="eperm", dns="ok"):
    return f"SOAKEGRESS {run} {seq} {ts} 10.0.2.9 listed={listed} port={port} outside={outside} dns={dns}"


def mtls_line(name, run, seq, ts, ok="ok", anon="tls-tlsv13_alert_certificate_required", wrong="forbidden",
              cserial="AA01", sserial="BB01"):
    return (f"SOAKMTLS {name} {run} {seq} {ts} ok={ok} anon={anon} wrong={wrong} "
            f"cserial={cserial} sserial={sserial}")


class Soak:
    """An evidence directory the checker's feature module reads: state.json
    with the harness's window bookkeeping, and numbered snapshots."""

    def __init__(self, directory):
        self.evidence = Path(directory)
        (self.evidence / "snapshots").mkdir()
        self.state = {}
        self.count = 0
        self.closed_at = None

    def check(self, now, files=None, window=False):
        """One check at NOW with FILES (name -> lines); its findings."""
        self.count += 1
        snapshot = self.evidence / "snapshots" / f"s{self.count}"
        snapshot.mkdir()
        for name, lines in (files or {}).items():
            (snapshot / f"network-{name}.log").write_text("".join(line + "\n" for line in lines))
        harness = {} if self.closed_at is None else {"window_closed_at": self.closed_at}
        (self.evidence / "state.json").write_text(json.dumps(harness))
        return network.findings(self.state, snapshot, now, window)

    def gates(self, elapsed):
        return {(row["feature"], row["check"]): row for row in network.gates(self.state, {}, elapsed)}


def healthy_files(start, rounds, run_prefix="r"):
    """Every probe working as it should, every 5 s from START."""
    files = {"soak-net-allowed": [], "soak-net-denied": [], "soak-egress": [], "soak-mtls-a": [],
             "soak-mtls-b": []}
    for seq in range(1, rounds + 1):
        ts = start + 5 * seq
        for index, address in enumerate(ADDRESSES):
            files["soak-net-allowed"].append(net_line(f"{run_prefix}a{index}", seq, ts, address, "ok"))
            files["soak-net-denied"].append(net_line(f"{run_prefix}d{index}", seq, ts, address, "eperm"))
            files["soak-egress"].append(egress_line(f"{run_prefix}e{index}", seq, ts))
            files["soak-mtls-a"].append(mtls_line("soak-mtls-a", f"{run_prefix}m{index}", seq, ts))
        files["soak-mtls-b"].append(mtls_line("soak-mtls-b", f"{run_prefix}b", seq, ts))
    return files


@contextlib.contextmanager
def soak():
    with tempfile.TemporaryDirectory() as directory:
        yield Soak(directory)


class Healthy(unittest.TestCase):
    """Every path doing what it should is no finding and every row PASS."""

    def test_a_healthy_soak_passes_every_row(self):
        with soak() as run:
            self.assertEqual(run.check(NOW), [])
            self.assertEqual(run.check(NOW + 300, healthy_files(NOW, 60)), [])
            rows = run.gates(600)
        self.assertEqual([row["verdict"] for row in rows.values()], ["PASS"] * 3 + ["FAIL"])
        isolation = rows[("Namespace isolation and `allow_from`",
                          "the listed caller reaches the target from every node; the unlisted one never connects")]
        self.assertIn("from 3 nodes", isolation["observed"])
        self.assertIn("unlisted refused 180 times (EPERM), connected 0", isolation["observed"])
        renewals = rows[("Workload identity", "certificates renew under live mutual TLS between workloads")]
        self.assertEqual((renewals["observed"], renewals["required"]), ("0 renewals", "≥ 1"))

    def test_the_rows_need_lines_not_just_no_failures(self):
        with soak() as run:
            run.check(NOW)
            rows = run.gates(3600)
        self.assertEqual({row["verdict"] for row in rows.values()}, {"FAIL"})

    def test_the_feature_is_on_probation(self):
        self.assertIs(network.PROBATION, True)

    def test_overlapping_reads_count_each_line_once(self):
        with soak() as run:
            run.check(NOW)
            files = healthy_files(NOW, 10)
            run.check(NOW + 60, files)
            run.check(NOW + 120, files)
        self.assertEqual(run.state["counts"]["allowed_lines"], 30)
        self.assertNotIn("allowed_missed", run.state["counts"])

    def test_a_gap_in_a_runs_lines_is_counted_as_missed(self):
        with soak() as run:
            run.check(NOW)
            run.check(NOW + 60, {"soak-net-allowed": [net_line("x", 1, NOW + 5, ADDRESSES[0], "ok"),
                                                      net_line("x", 5, NOW + 25, ADDRESSES[0], "ok")]})
            rows = run.gates(60)
        self.assertEqual(run.state["counts"]["allowed_missed"], 3)
        self.assertIn("3 lines missed", next(iter(rows.values()))["observed"])

    def test_a_settle_check_without_files_reads_nothing(self):
        with soak() as run:
            self.assertEqual(run.check(NOW), [])
            self.assertEqual(run.check(NOW + 10), [])
        self.assertEqual(run.state.get("counts", {}), {})


class Isolation(unittest.TestCase):
    """The unlisted caller never connects, faults included; the listed one
    reaches the target from every node."""

    def test_an_unlisted_caller_that_connects_fails_even_inside_a_fault_window(self):
        for verdict in ("ok", "http"):
            with self.subTest(verdict=verdict), soak() as run:
                run.check(NOW)
                found = run.check(NOW + 60, {"soak-net-denied": [net_line("d", 1, NOW + 5, ADDRESSES[1], verdict)]},
                                  window=True)
                self.assertEqual([(item["check"], item["severity"], item["target"]) for item in found],
                                 [("network-denied", "fail", ADDRESSES[1])])
                self.assertIn(f"soak-net-target ({verdict})", found[0]["detail"])

    def test_an_unlisted_caller_that_never_got_an_eperm_proves_nothing(self):
        with soak() as run:
            run.check(NOW)
            files = healthy_files(NOW, 60)
            files["soak-net-denied"] = [line.replace(" eperm", " dns") for line in files["soak-net-denied"]]
            self.assertEqual(run.check(NOW + 300, files), [])
            row = next(iter(run.gates(600).values()))
        self.assertEqual(row["verdict"], "FAIL")
        self.assertIn("unlisted refused 0 times", row["observed"])

    def test_the_listed_caller_must_get_through_from_every_node(self):
        with soak() as run:
            run.check(NOW)
            files = healthy_files(NOW, 60)
            files["soak-net-allowed"] = [line for line in files["soak-net-allowed"] if ADDRESSES[2] not in line]
            run.check(NOW + 300, files)
            row = next(iter(run.gates(600).values()))
        self.assertEqual(row["verdict"], "FAIL")
        self.assertIn("from 2 nodes", row["observed"])

    def test_container_addresses_name_their_nodes_by_their_23(self):
        self.assertEqual(network.node_of("10.0.3.200"), "10.0.2.0/23")
        self.assertEqual(network.node_of("10.0.2.1"), "10.0.2.0/23")
        self.assertEqual(network.node_of("10.0.4.1"), "10.0.4.0/23")
        self.assertEqual(network.node_of("-"), "-")


class Outages(unittest.TestCase):
    """A working path may fail for at most a minute outside fault windows."""

    def failing(self, start, end, run="a", address=ADDRESSES[0]):
        """Lines from START to END, ok at both ends and failing between."""
        lines, seq = [], 0
        for ts in range(start, end + 1, 5):
            seq += 1
            verdict = "ok" if ts in (start, end) else "eperm"
            lines.append(net_line(run, seq, ts, address, verdict))
        return lines

    def test_an_outage_over_a_minute_outside_windows_fails(self):
        with soak() as run:
            run.check(NOW)
            found = run.check(NOW + 300, {"soak-net-allowed": self.failing(NOW + 10, NOW + 100)})
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("network-allowed", "fail")])
        self.assertIn("for 85 s outside fault windows", found[0]["detail"])
        self.assertEqual(run.state["longest"]["allowed"], 85)

    def test_an_outage_of_a_minute_is_allowed(self):
        with soak() as run:
            run.check(NOW)
            self.assertEqual(run.check(NOW + 300, {"soak-net-allowed": self.failing(NOW + 10, NOW + 75)}), [])
        self.assertEqual(run.state["longest"]["allowed"], 60)

    def test_an_outage_inside_a_window_is_excused(self):
        with soak() as run:
            run.check(NOW)
            run.check(NOW + 10, window=True)
            run.check(NOW + 100, window=True)
            run.closed_at = NOW + 120
            found = run.check(NOW + 300, {"soak-net-allowed": self.failing(NOW + 20, NOW + 110)})
        self.assertEqual(found, [])
        self.assertEqual(run.state["windows"][-1], [NOW, NOW + 120])

    def test_only_the_part_outside_a_window_counts(self):
        with soak() as run:
            run.check(NOW)
            run.check(NOW + 10, window=True)
            run.closed_at = NOW + 50
            run.check(NOW + 60)
            found = run.check(NOW + 400, {"soak-net-allowed": self.failing(NOW + 20, NOW + 200)})
        self.assertEqual(len(found), 1)
        self.assertIn("for 150 s outside fault windows", found[0]["detail"])

    def test_a_window_opened_and_closed_between_two_checks_still_excuses(self):
        with soak() as run:
            run.check(NOW)
            run.check(NOW + 30)
            run.closed_at = NOW + 150
            found = run.check(NOW + 300, {"soak-net-allowed": self.failing(NOW + 40, NOW + 140)})
        self.assertEqual(found, [])
        self.assertIn([NOW + 30, NOW + 150], run.state["windows"])

    def test_everything_before_the_first_check_is_setup(self):
        with soak() as run:
            run.check(NOW)
            self.assertEqual(run.check(NOW + 300, {"soak-net-allowed": self.failing(NOW - 200, NOW + 10)}), [])

    def test_an_outage_still_going_fails_once_it_passes_a_minute(self):
        lines = [net_line("a", 1, NOW + 5, ADDRESSES[0], "ok")] + [
            net_line("a", seq, NOW + 5 * seq, ADDRESSES[0], "refused") for seq in range(2, 20)]
        with soak() as run:
            run.check(NOW)
            found = run.check(NOW + 300, {"soak-net-allowed": lines})
            again = run.check(NOW + 600, {"soak-net-allowed": lines + [
                net_line("a", 20, NOW + 100, ADDRESSES[0], "refused")]})
        self.assertEqual(len(found), 1)
        self.assertIn("still failing", found[0]["detail"])
        self.assertEqual(again, [], "one finding per outage")

    def test_uncovered_is_the_longest_stretch_outside_every_window(self):
        windows = [[0, 10], [50, 60], [90, None]]
        self.assertEqual(network.uncovered(windows, 5, 100), 40)
        self.assertEqual(network.uncovered(windows, 0, 10), 0)
        self.assertEqual(network.uncovered(windows, 95, 500), 0)
        self.assertEqual(network.uncovered([], 5, 65), 60)


class Egress(unittest.TestCase):
    """The listed port works and names resolve; the unlisted port and the
    outside address never connect."""

    def test_reaching_an_unlisted_destination_fails_at_once(self):
        for field, verdict in (("port", "ok"), ("outside", "http")):
            with self.subTest(field=field), soak() as run:
                run.check(NOW)
                found = run.check(NOW + 60, {"soak-egress": [egress_line("e", 1, NOW + 5, **{field: verdict})]},
                                  window=True)
                self.assertEqual([(item["check"], item["severity"]) for item in found], [("network-egress", "fail")])
                self.assertIn(f"{field} ({verdict})", found[0]["detail"])

    def test_a_name_that_stops_resolving_is_an_outage(self):
        lines = [egress_line("e", seq, NOW + 5 * seq, dns="ok" if seq in (1, 30) else "fail") for seq in range(1, 31)]
        with soak() as run:
            run.check(NOW)
            found = run.check(NOW + 300, {"soak-egress": lines})
        self.assertEqual([item["check"] for item in found], ["network-egress"])

    def test_refusals_count_only_the_connect_hooks(self):
        with soak() as run:
            run.check(NOW)
            run.check(NOW + 60, {"soak-egress": [egress_line("e", 1, NOW + 5, outside="timeout")]})
        self.assertEqual(run.state["counts"].get("egress_outside_refused", 0), 0)
        self.assertEqual(run.state["counts"]["egress_port_refused"], 1)


class Mtls(unittest.TestCase):
    """Mutual TLS works and survives renewals; no certificate or the wrong
    identity is refused."""

    def test_admitting_a_peer_without_the_right_identity_fails_at_once(self):
        for field in ("anon", "wrong"):
            with self.subTest(field=field), soak() as run:
                run.check(NOW)
                found = run.check(NOW + 60, {"soak-mtls-a": [mtls_line("soak-mtls-a", "m", 1, NOW, **{field: "ok"})]})
                self.assertEqual([(item["check"], item["severity"]) for item in found], [("network-mtls", "fail")])

    def test_a_certificate_that_changes_inside_a_run_is_a_renewal(self):
        lines = [mtls_line("soak-mtls-a", "m", seq, NOW + 5 * seq, cserial="AA01" if seq < 5 else "AA02")
                 for seq in range(1, 10)]
        # A new run has a new certificate: that's a start, not a renewal.
        lines.append(mtls_line("soak-mtls-a", "n", 1, NOW + 50, cserial="AA03"))
        with soak() as run:
            run.check(NOW)
            run.check(NOW + 60, {"soak-mtls-a": lines})
            rows = run.gates(3600)
        self.assertEqual(run.state["counts"]["mtls_renewals"], 1)
        renewals = rows[("Workload identity", "certificates renew under live mutual TLS between workloads")]
        self.assertEqual((renewals["observed"], renewals["verdict"]), ("1 renewals", "PASS"))
        self.assertEqual(network.gates(run.state, {}, 3 * 3600)[-1]["verdict"], "FAIL")

    def test_a_failed_exchange_is_an_outage_and_runs_are_kept_apart_by_name(self):
        lines = [mtls_line("soak-mtls-b", "m", seq, NOW + 5 * seq, ok="ok" if seq in (1, 30) else "tls-unknown_ca")
                 for seq in range(1, 31)]
        healthy = [mtls_line("soak-mtls-a", "m", seq, NOW + 5 * seq) for seq in range(1, 31)]
        with soak() as run:
            run.check(NOW)
            found = run.check(NOW + 300, {"soak-mtls-b": lines, "soak-mtls-a": healthy})
        self.assertEqual([item["check"] for item in found], ["network-mtls"])
        self.assertIn("mtls:soak-mtls-b/m", run.state["runs"])
        self.assertIn("mtls:soak-mtls-a/m", run.state["runs"])

    def test_a_refusal_counts_only_when_the_peer_itself_refused(self):
        with soak() as run:
            run.check(NOW)
            run.check(NOW + 60, {"soak-mtls-a": [
                mtls_line("soak-mtls-a", "m", 1, NOW, anon="eperm", wrong="refused"),
                mtls_line("soak-mtls-a", "m", 2, NOW + 5, anon="closed", wrong="forbidden")]})
        self.assertEqual((run.state["counts"]["mtls_anon_refused"], run.state["counts"]["mtls_wrong_refused"]), (1, 1))


class ThroughTheChecker(unittest.TestCase):
    """sustained_check loads the module, and probation turns its failures
    into warnings."""

    def test_a_failure_on_probation_is_a_warning(self):
        saved = checker.FEATURE_DIRECTORY
        checker.FEATURE_DIRECTORY = RELEASE / "soak_features"
        checker.forget_feature_modules()
        try:
            with tempfile.TemporaryDirectory() as directory:
                snapshot = Path(directory) / "snapshots" / "s1"
                snapshot.mkdir(parents=True)
                (snapshot / "network-soak-net-denied.log").write_text(net_line("d", 1, NOW, ADDRESSES[0], "ok") + "\n")
                state = {}
                found = checker.feature_findings(state, {"features": ["network"]}, snapshot, NOW + 10, False)
                rows = checker.feature_gates(state, {"features": ["network"]}, 600)
        finally:
            checker.FEATURE_DIRECTORY = saved
            checker.forget_feature_modules()
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("network-denied", "warn")])
        self.assertIn("network", state["feature_probation"])
        self.assertTrue(all(row["probation"] for row in rows))


class Workloads(unittest.TestCase):
    """network.toml's apps and network.sh's counts agree, and every app
    follows the soak's own rules."""

    def test_the_feature_runs_the_apps_its_checks_read(self):
        self.assertEqual(sorted(apps()), ["soak-egress", "soak-mtls-a", "soak-mtls-b", "soak-net-allowed",
                                          "soak-net-denied", "soak-net-target"])

    def test_the_target_lets_in_only_the_allowed_caller(self):
        config = apps()
        self.assertEqual(config["soak-net-target"]["firewall"]["allow_from"], ["soak-callers/soak-net-allowed"])
        self.assertEqual(config["soak-net-allowed"]["namespace"], config["soak-net-denied"]["namespace"])
        self.assertNotEqual(config["soak-net-allowed"]["namespace"], config["soak-net-target"]["namespace"])
        self.assertEqual(config["soak-net-allowed"]["command"], config["soak-net-denied"]["command"])

    def test_the_mtls_pair_runs_one_script_and_names_each_other(self):
        config = apps()
        self.assertEqual(config["soak-mtls-a"]["command"], config["soak-mtls-b"]["command"])
        self.assertEqual(config["soak-mtls-a"]["env"]["SOAK_MTLS_PEER"], "soak-mtls-b")
        self.assertEqual(config["soak-mtls-b"]["env"]["SOAK_MTLS_PEER"], "soak-mtls-a")

    def test_every_image_is_pinned_and_every_app_has_a_memory_limit(self):
        for name, app in apps().items():
            with self.subTest(app=name):
                self.assertIn("@sha256:", app["image"])
                self.assertIn("-", app["memory"])
                self.assertTrue(name.startswith("soak-"))

    def test_the_probes_roll_with_the_generation_and_the_mtls_pair_does_not(self):
        for name, app in apps().items():
            with self.subTest(app=name):
                self.assertEqual("SOAK_GENERATION" in app.get("env", {}), not name.startswith("soak-mtls"))

    def test_the_setup_waits_for_every_instance(self):
        result = bash(f'. "{FEATURE_SH}"\nwant=()\nfeature_network_want\nprintf "%s\\n" "${{want[@]}}"')
        self.assertEqual(result.returncode, 0, result.stderr)
        want = dict(item.split("=") for item in result.stdout.split())
        expected = {name: 3 if app.get("replicas") == "*" else app.get("replicas", 1) for name, app in apps().items()}
        self.assertEqual({name: int(count) for name, count in want.items()}, expected)

    def test_the_catalogue_pulse_runs_the_firewall_cases(self):
        body = shell_functions("qualify-sustained.sh")["catalogue_pulse"]
        # Other features add their own groups to the same list.
        groups = re.search(r"--filter (\S+)", body).group(1).split(",")
        self.assertIn("firewall", groups)

    def test_the_shell_hooks_pass_shellcheck(self):
        if shutil.which("shellcheck") is None:
            self.skipTest("shellcheck isn't installed")
        result = subprocess.run(["shellcheck", "-x", str(FEATURE_SH)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)


class Collect(unittest.TestCase):
    """network.sh reads every probe's lines at heavy checks only, from just
    before the last whole read."""

    def collect(self, kind, mark=None, failing=""):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "snap").mkdir()
            if mark is not None:
                (evidence / ".network-collected").write_text(f"{mark}\n")
            log = evidence / "calls"
            script = f"""set -euo pipefail
evidence={evidence}
. "{FEATURE_SH}"
date() {{ echo {NOW}; }}
rel() {{ echo "$*" >> {log}; echo "line from $2"; [ "$2" != "{failing}" ]; }}
status=0
feature_network_collect "$evidence/snap" {kind} || status=$?
echo "status $status"
"""
            result = bash(script)
            self.assertEqual(result.returncode, 0, result.stderr)
            calls = log.read_text().splitlines() if log.exists() else []
            files = sorted(path.name for path in (evidence / "snap").glob("*.log"))
            mark_now = (evidence / ".network-collected").read_text().strip() if (
                evidence / ".network-collected").exists() else None
            return result.stdout.split()[-1], calls, files, mark_now

    def test_a_settle_check_reads_nothing(self):
        self.assertEqual(self.collect("settle"), ("0", [], [], None))

    def test_the_first_heavy_read_reaches_back_fifteen_minutes(self):
        status, calls, files, mark = self.collect("heavy")
        self.assertEqual(status, "0")
        self.assertEqual(calls[0], f"logs soak-net-allowed --namespace soak-callers --since {NOW - 900} --tail 50000")
        self.assertEqual([call.split()[1] for call in calls],
                         ["soak-net-allowed", "soak-net-denied", "soak-egress", "soak-mtls-a", "soak-mtls-b"])
        self.assertEqual(files, ["network-soak-egress.log", "network-soak-mtls-a.log", "network-soak-mtls-b.log",
                                 "network-soak-net-allowed.log", "network-soak-net-denied.log"])
        self.assertEqual(mark, str(NOW))

    def test_a_later_read_overlaps_the_last_by_two_minutes_and_never_reaches_past_an_hour(self):
        _, calls, _, _ = self.collect("heavy", mark=NOW - 300)
        self.assertIn(f"--since {NOW - 420} ", calls[0])
        _, calls, _, _ = self.collect("heavy", mark=NOW - 7200)
        self.assertIn(f"--since {NOW - 3600} ", calls[0])

    def test_a_failed_read_keeps_the_mark_and_reports_an_error(self):
        status, calls, _, mark = self.collect("heavy", mark=NOW - 300, failing="soak-egress")
        self.assertEqual((status, len(calls), mark), ("1", 5, str(NOW - 300)))


def refused(verdict):
    """Did the peer itself refuse the exchange? It may send an alert or just
    close the connection (network.count_refusals counts the same)."""
    return verdict.startswith("tls-") or verdict in ("closed", "reset")


def free_port():
    """A leased port, not one from bind(0): the script binds it later, on the
    wildcard address, and on macOS that bind succeeds beside another
    process's 127.0.0.1 listener on a released port, which then answers for
    it (#3030)."""
    return leased_ports.lease_port()


class ProbeScripts(unittest.TestCase):
    """The busybox probes print the lines the checker parses, with the
    verdict wget's answer means. busybox's wget, ip and httpd are stand-ins;
    `sleep` ends the loop after one round."""

    def run_probe(self, app, wget):
        script = apps()[app]["command"][2]
        with tempfile.TemporaryDirectory() as directory:
            bin_directory = Path(directory) / "bin"
            bin_directory.mkdir()
            stand_ins = {
                "wget": f"#!/bin/sh\nfor url; do :; done\n{wget}\n",
                "ip": "#!/bin/sh\necho '1: lo'\necho '    inet 127.0.0.1/8 scope host lo'\n"
                      "echo '2: eth0'\necho '    inet 10.0.4.7/23 scope global eth0'\n",
                "httpd": "#!/bin/sh\nexit 0\n",
                "nslookup": "#!/bin/sh\necho 'Name: soak-net-target.soak-net.internal'\necho 'Address: 127.128.4.2'\n",
                "sleep": "#!/bin/sh\nkill -TERM $PPID\n",
            }
            for name, body in stand_ins.items():
                (bin_directory / name).write_text(body)
                (bin_directory / name).chmod(0o755)
            env = dict(os.environ, PATH=f"{bin_directory}:{os.environ['PATH']}", SOAK_SRV=str(Path(directory) / "srv"))
            result = subprocess.run(["sh", "-c", script], capture_output=True, text=True, env=env, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.strip()

    def test_the_callers_verdicts(self):
        cases = {
            "echo TARGET-OK": "ok",
            "echo \"wget: can't connect to remote host (127.128.3.4): Operation not permitted\" >&2; exit 1": "eperm",
            "echo \"wget: can't connect to remote host (127.128.3.4): Connection refused\" >&2; exit 1": "refused",
            "echo \"wget: bad address 'soak-net-target.soak-net.internal'\" >&2; exit 1": "dns",
            "echo 'wget: download timed out' >&2; exit 1": "timeout",
            "echo 'wget: server returned error: HTTP/1.1 404 Not Found' >&2; exit 1": "http",
            "echo something else >&2; exit 1": "other",
        }
        for wget, verdict in cases.items():
            for app in ("soak-net-allowed", "soak-net-denied"):
                with self.subTest(app=app, verdict=verdict):
                    line = self.run_probe(app, wget)
                    match = network.NET_LINE.search(line)
                    self.assertIsNotNone(match, line)
                    self.assertEqual((match[2], match[4], match[5]), ("1", "10.0.4.7", verdict))
                    self.assertRegex(match[1], r"^[0-9a-f]{12}$")

    def test_the_egress_probe_dials_its_own_address_and_an_outside_one(self):
        wget = ('case $url in\n'
                '  http://10.0.4.7:8080/) echo LISTED-OK ;;\n'
                '  http://10.0.4.7:8081/) echo "wget: can\'t connect to remote host: Operation not permitted" >&2; exit 1 ;;\n'
                '  http://1.1.1.1:443/) echo "wget: can\'t connect to remote host: Operation not permitted" >&2; exit 1 ;;\n'
                '  *) echo "unexpected $url" >&2; exit 1 ;;\n'
                'esac')
        line = self.run_probe("soak-egress", wget)
        match = network.EGRESS_LINE.search(line)
        self.assertIsNotNone(match, line)
        self.assertEqual(match.groups()[3:], ("10.0.4.7", "ok", "eperm", "eperm", "ok"))

    def test_the_egress_allowlist_lists_only_the_port_the_probe_expects_to_reach(self):
        self.assertEqual(apps()["soak-egress"]["egress"]["allow"], ["10.0.0.0/8:8080"])


class MtlsScript(unittest.TestCase):
    """The mTLS pair's script against a throwaway PKI shaped like the
    cluster's: it completes mutual TLS, refuses no certificate and the
    wrong identity, and picks up a renewed certificate and a two-CA trust
    bundle without a restart."""

    def setUp(self):
        if shutil.which("openssl") is None:
            self.skipTest("openssl isn't installed")
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.directory)
        self.script = apps()["soak-mtls-a"]["command"][2]
        self.processes = []
        self.addCleanup(self.stop)
        self.ca("root", None)
        self.ca("workload", "root")

    def stop(self):
        for process in self.processes:
            process.kill()
            process.communicate()

    def openssl(self, *arguments):
        subprocess.run(["openssl", *arguments], check=True, capture_output=True, cwd=self.directory)

    def ca(self, name, parent):
        self.openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", f"{name}.key")
        if parent is None:
            self.openssl("req", "-x509", "-new", "-key", f"{name}.key", "-out", f"{name}.pem", "-subj", f"/CN={name}",
                         "-days", "2", "-addext", "basicConstraints=critical,CA:true")
            return
        (self.directory / "ca.ext").write_text("basicConstraints=critical,CA:true,pathlen:0\n"
                                               "keyUsage=critical,keyCertSign,cRLSign\n")
        self.openssl("req", "-new", "-key", f"{name}.key", "-out", f"{name}.csr", "-subj", f"/CN={name}")
        self.openssl("x509", "-req", "-in", f"{name}.csr", "-CA", f"{parent}.pem", "-CAkey", f"{parent}.key",
                     "-CAcreateserial", "-out", f"{name}.pem", "-days", "2", "-extfile", "ca.ext")

    def identity(self, app, ca="workload", trusted=("workload",), trust_domain="soak-test"):
        """Write APP's identity files, as Bun does, signed by CA: made aside,
        then each file replaced whole, cert.pem, key.pem and ca.pem back to
        back (sesame::identity's atomic writes). The script reads them while
        a renewal runs, and its three tries 0.2 s apart cover only Bun's
        moment between two renames. Writing in place left key.pem new and
        cert.pem old for as long as two openssl runs took, seconds on a
        loaded host, and the round in that gap failed (#3137)."""
        uri = f"spiffe://{trust_domain}/ns/soak-mtls/app/{app}"
        folder = self.directory / app
        folder.mkdir(exist_ok=True)
        staging = self.directory / f"{app}.staging"
        staging.mkdir(exist_ok=True)
        work = staging.name
        self.openssl("ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", f"{work}/key.pem")
        (staging / "leaf.ext").write_text(f"subjectAltName=URI:{uri}\nextendedKeyUsage=serverAuth,clientAuth\n"
                                          "keyUsage=critical,digitalSignature,keyEncipherment\n")
        subject = "/CN=" + uri.replace("/", "\\/")
        self.openssl("req", "-new", "-key", f"{work}/key.pem", "-out", f"{work}/csr", "-subj", subject)
        self.openssl("x509", "-req", "-in", f"{work}/csr", "-CA", f"{ca}.pem", "-CAkey", f"{ca}.key",
                     "-CAcreateserial", "-out", f"{work}/cert.pem", "-days", "1", "-extfile", f"{work}/leaf.ext")
        bundle = "".join((self.directory / f"{name}.pem").read_text() for name in (*trusted, "root"))
        (staging / "ca.pem").write_text(bundle)
        payload = json.dumps({"sub": uri}).encode()
        import base64
        encoded = base64.urlsafe_b64encode(payload).decode().rstrip("=")
        (staging / "token").write_text(f"eyJhbGciOiJFZERTQSJ9.{encoded}.c2lnbmF0dXJl\n")
        result = subprocess.run(["openssl", "x509", "-in", f"{work}/cert.pem", "-noout", "-serial"], check=True,
                                capture_output=True, text=True, cwd=self.directory)
        for name in ("token", "cert.pem", "key.pem", "ca.pem"):
            os.replace(staging / name, folder / name)
        return result.stdout.strip().split("=", 1)[1]

    def start(self, app, peer, port, peer_port, rounds=0):
        env = dict(os.environ, SOAK_IDENTITY_DIR=str(self.directory / app), SOAK_MTLS_PEER=peer,
                   SOAK_MTLS_PEER_HOST="127.0.0.1", SOAK_MTLS_PORT=str(port), SOAK_MTLS_PEER_PORT=str(peer_port),
                   SOAK_MTLS_HEALTH_PORT=str(free_port()), SOAK_MTLS_EVERY="0.2", SOAK_MTLS_ROUNDS=str(rounds))
        process = subprocess.Popen(["python3", "-c", self.script], stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, text=True, env=env)
        self.processes.append(process)
        return process

    def serve(self, app, peer, port, peer_port):
        """Start APP in the background and wait until it answers on PORT
        itself. A connection alone would accept any listener there; each
        round's `wrong=` exchange is the script asking its own port, and
        `forbidden` is its own answer to its own certificate (#3030). A
        reader thread keeps the pipe drained after that."""
        process = self.start(app, peer, port, peer_port)
        lines = queue.Queue()
        reader = threading.Thread(target=lambda: [lines.put(line) for line in process.stdout], daemon=True)
        reader.start()
        deadline = time.monotonic() + 20
        seen = []
        while time.monotonic() < deadline:
            with contextlib.suppress(queue.Empty):
                line = lines.get(timeout=0.5)
                seen.append(line)
                if " wrong=forbidden " in line:
                    return process
            self.assertIsNone(process.poll(), f"{app} exited: {process.stderr.read()}")
        self.fail(f"{app} never answered on its own port {port}: {seen}")

    def lines(self, process):
        stdout, stderr = process.communicate(timeout=60)
        self.assertEqual(process.returncode, 0, stderr)
        parsed = [network.MTLS_LINE.search(line) for line in stdout.splitlines()]
        self.assertTrue(parsed and all(parsed), stdout)
        return [dict(item.split("=", 1) for item in match[5].split()) for match in parsed]

    def rounds(self, process):
        """PROCESS's rounds as they come, each line's fields, read on a
        thread so a stalled script fails the test instead of hanging it. A
        round is three exchanges, each bounded by the script's 4 s connect
        and socket timeouts and the server's 10 s, so a minute without a
        line is a stalled script."""
        lines = queue.Queue()
        reader = threading.Thread(target=lambda: [lines.put(line) for line in process.stdout], daemon=True)
        reader.start()
        while True:
            try:
                line = lines.get(timeout=60)
            except queue.Empty:
                self.fail(f"no round in 60 s; exit status {process.poll()}")
            match = network.MTLS_LINE.search(line)
            self.assertIsNotNone(match, line)
            yield dict(item.split("=", 1) for item in match[5].split())

    def pair(self, rounds=3):
        """soak-mtls-b serving in the background; soak-mtls-a's lines."""
        port_a, port_b = free_port(), free_port()
        self.serve("soak-mtls-b", "soak-mtls-a", port_b, port_a)
        return self.lines(self.start("soak-mtls-a", "soak-mtls-b", port_a, port_b, rounds))

    def test_mutual_tls_with_spiffe_identities(self):
        serial_a = self.identity("soak-mtls-a")
        serial_b = self.identity("soak-mtls-b")
        lines = self.pair()
        for fields in lines:
            self.assertEqual((fields["ok"], fields["wrong"]), ("ok", "forbidden"), fields)
            self.assertTrue(refused(fields["anon"]), fields)
            self.assertEqual((fields["cserial"], fields["sserial"]), (serial_a, serial_b))

    def test_a_peer_signed_by_another_ca_is_refused(self):
        self.ca("stranger", "root")
        self.identity("soak-mtls-a", ca="stranger", trusted=("workload",))
        self.identity("soak-mtls-b")
        lines = self.pair()
        self.assertTrue(all(refused(fields["ok"]) for fields in lines), lines)

    def test_a_server_with_another_identity_is_refused(self):
        self.identity("soak-mtls-a")
        self.identity("soak-mtls-b", trust_domain="elsewhere")
        lines = self.pair()
        self.assertEqual({fields["ok"] for fields in lines}, {"wrong-server"})

    def test_a_renewed_certificate_and_a_two_ca_bundle_are_used_without_a_restart(self):
        self.identity("soak-mtls-a")
        self.identity("soak-mtls-b")
        port_a, port_b = free_port(), free_port()
        self.serve("soak-mtls-b", "soak-mtls-a", port_b, port_a)
        client = self.start("soak-mtls-a", "soak-mtls-b", port_a, port_b)
        rounds = self.rounds(client)
        self.assertEqual(next(rounds)["ok"], "ok")
        # A Workload CA rotation: both trust the old and the new CA, and
        # soak-mtls-b's renewal comes from the new one.
        self.ca("workload2", "root")
        renewed_a = self.identity("soak-mtls-a", trusted=("workload", "workload2"))
        renewed_b = self.identity("soak-mtls-b", ca="workload2", trusted=("workload", "workload2"))
        # Rounds that started before the renewal finished show the old
        # certificates; once one shows both new ones, every later round
        # does. Every round, before, during and after, succeeds: each file
        # is replaced whole, so a load never sees two of them mismatched
        # for longer than the script's retries last. However long the
        # renewal took, which a fixed number of rounds didn't allow (#3137).
        renewed = (renewed_a, renewed_b)
        fields = next(rounds)
        while (fields["cserial"], fields["sserial"]) != renewed:
            self.assertEqual(fields["ok"], "ok", fields)
            fields = next(rounds)
        for _ in range(3):
            self.assertEqual((fields["ok"], fields["cserial"], fields["sserial"]), ("ok", *renewed), fields)
            fields = next(rounds)


class Teardown(unittest.TestCase):
    """Dropped at setup, network deletes every app in network.toml, each in its namespace."""

    def test_teardown_deletes_every_app_network_applies(self):
        import test_soak_feature_layer as layer
        deleted, result = layer.teardown_deletes("network")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(deleted, layer.workloads_in(FEATURE_TOML.read_text()))


if __name__ == "__main__":
    unittest.main()
