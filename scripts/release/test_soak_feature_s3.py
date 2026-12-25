"""The s3 soak feature (the soak coverage plan's chunk N, #2646): Parquet
export to an S3 server on the host, and SQL search over the bucket.

The checks run on snapshot fixtures, the bucket inventory on recorded
ListObjectsV2 answers with the object reads stubbed, and the shell hooks
with the harness's helpers stubbed, so nothing here needs a VM or an S3
server."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import sustained_check as checker

RELEASE = Path(__file__).resolve().parent
FEATURE_SH = RELEASE / "sustained" / "features" / "s3.sh"
HELPER = RELEASE / "soak_features" / "s3.py"
NOW = 1_790_000_000
NODE = "rb-a-1"


def s3():
    return checker.feature_modules()["s3"]


def digest(data):
    return hashlib.sha256(data).hexdigest()


def listing(keys, truncated=False, token=None):
    """A ListObjectsV2 answer, as SeaweedFS and AWS write it."""
    contents = "".join(f"<Contents><Key>{key}</Key><Size>{size}</Size></Contents>" for key, size in keys)
    more = f"<IsTruncated>{'true' if truncated else 'false'}</IsTruncated>"
    if token:
        more += f"<NextContinuationToken>{token}</NextContinuationToken>"
    return ('<?xml version="1.0" encoding="UTF-8"?>'
            '<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>soak-export</Name>'
            f"{contents}{more}</ListBucketResult>")


def snapshot(directory, files):
    path = Path(directory)
    path.mkdir(parents=True, exist_ok=True)
    for name, value in files.items():
        if isinstance(value, list):
            value = "".join(json.dumps(item) + "\n" for item in value)
        (path / name).write_text(value if isinstance(value, str) else json.dumps(value))
    return path


class Listing(unittest.TestCase):
    def test_keys_sizes_and_the_continuation_token(self):
        keys, token = s3().parse_listing(listing([("logs/rb-a-1/x-logs_1.parquet", 10)], True, "abc"))
        self.assertEqual((keys, token), ([("logs/rb-a-1/x-logs_1.parquet", 10)], "abc"))
        self.assertEqual(s3().parse_listing(listing([]))[0], [])
        self.assertIsNone(s3().parse_listing(listing([]))[1])

    def test_a_listing_that_is_not_xml_is_an_error(self):
        with self.assertRaises(ValueError):
            s3().parse_listing("<Error><Code>NoSuchBucket</Code></Error>")


class Inventory(unittest.TestCase):
    """The bucket side of the byte-for-byte check, in the core's export
    line format, so sustained_check.export_findings judges it."""

    def test_new_objects_are_hashed_and_verified_ones_are_not_read_again(self):
        good, bad = b"parquet one", b"parquet two"
        objects = {f"logs/{NODE}/{digest(good)}-logs_1.parquet": good,
                   f"logs/{NODE}/{digest(b'other')}-logs_2.parquet": bad,
                   f"logs/{NODE}/{digest(b'old')}-logs_0.parquet": b"old"}
        reads = []

        def fetch(key):
            reads.append(key)
            return digest(objects[key])

        verified = {f"logs/{NODE}/{digest(b'old')}-logs_0.parquet"}
        lines, newly = s3().inventory(sorted(objects), verified, fetch, prefix="logs/")
        self.assertEqual(len(reads), 2)
        self.assertIn(f"dest logs {NODE}/{digest(b'old')}-logs_0.parquet verified", lines)
        self.assertIn(f"dest logs {NODE}/{digest(good)}-logs_1.parquet {digest(good)}", lines)
        self.assertIn(f"dest logs {NODE}/{digest(b'other')}-logs_2.parquet {digest(bad)}", lines)
        self.assertEqual(newly, {f"logs/{NODE}/{digest(good)}-logs_1.parquet"})

    def test_a_key_that_is_not_an_archive_name_is_left_out(self):
        lines, _ = s3().inventory([f"logs/{NODE}/.checkpoint", "logs/stray.parquet"], set(), lambda key: "x",
                                  prefix="logs/")
        self.assertEqual(lines, [])

    def test_the_core_export_check_judges_the_lines(self):
        data = b"parquet"
        state = {}
        first = f"src logs logs_1.parquet {digest(data)}\n"
        self.assertEqual(checker.export_findings(state, "s3", first), [])
        # Pruned, and in the bucket: nothing lost.
        second = f"dest logs {NODE}/{digest(data)}-logs_1.parquet {digest(data)}\n"
        self.assertEqual(checker.export_findings(state, "s3", second), [])
        # Pruned, and not in the bucket: lost.
        checker.export_findings(state, "s3", f"src logs logs_2.parquet {digest(b'two')}\n")
        lost = checker.export_findings(state, "s3", "")
        self.assertEqual([item["check"] for item in lost], ["export-lost"])


class Findings(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.state = {}

    def tearDown(self):
        self.temp.cleanup()

    def check(self, name, files, fault_window=False):
        return s3().findings(self.state, snapshot(self.root / name, files), NOW, fault_window)

    def test_a_file_pruned_after_it_reached_the_bucket_is_fine(self):
        data = digest(b"a")
        self.assertEqual(self.check("s1", {"s3-export.txt": f"src logs logs_1.parquet {data}\n",
                                           "s3-server.json": {"alive": True}}), [])
        found = self.check("s2", {"s3-export.txt": f"dest logs {NODE}/{data}-logs_1.parquet {data}\n"})
        self.assertEqual(found, [])
        self.assertEqual(self.state["objects"], 1)

    def test_a_pruned_file_missing_from_the_bucket_or_different_there_fails(self):
        data = digest(b"a")
        self.check("s1", {"s3-export.txt": f"src logs logs_1.parquet {data}\n"})
        found = self.check("s2", {"s3-export.txt": f"dest logs {NODE}/{data}-logs_2.parquet {digest(b'x')}\n"})
        self.assertEqual(sorted(item["check"] for item in found), ["export-corrupt", "export-lost"])
        self.assertEqual((self.state["lost"], self.state["corrupt"]), (1, 1))

    def test_no_inventory_this_time_judges_nothing(self):
        self.check("s1", {"s3-export.txt": f"src logs logs_1.parquet {digest(b'a')}\n"})
        self.assertEqual(self.check("s2", {}), [])
        self.assertEqual(self.state["export_seen"]["s3"], {f"logs logs_1.parquet": digest(b"a")})

    def test_a_dead_server_fails(self):
        found = self.check("s1", {"s3-server.json": {"alive": False}})
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("s3-server", "fail")])

    def test_a_server_an_earlier_harness_started_is_a_warning(self):
        found = self.check("s1", {"s3-server.json": {"alive": False, "harness": 2, "stopped": {"parent": 1}}})
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("s3-server", "warn")])

    def test_a_failed_search_fails_once(self):
        search = dict(kind="search", id="c0-search", start=NOW, end=NOW + 2, outcome="failed",
                      detail="No suitable object store found for s3://soak-export/logs/rb-a-1")
        found = self.check("s1", {"s3-actions.jsonl": [search]})
        self.assertEqual([(item["check"], item["severity"]) for item in found], [("s3-search", "fail")])
        self.assertIn("No suitable object store", found[0]["detail"])
        self.assertEqual(self.check("s2", {"s3-actions.jsonl": [search]}), [])


class Gates(unittest.TestCase):
    def gates(self, state, tier="final"):
        return {row["check"]: row for row in s3().gates(state, {"tier": tier}, 3600)}

    def test_a_clean_run_passes(self):
        state = dict(objects=40, lost=0, corrupt=0,
                     searches=[dict(id=f"c{i}-search", clean=True, rows=100 + i) for i in range(8)])
        rows = self.gates(state)
        self.assertEqual({row["verdict"] for row in rows.values()}, {"PASS"}, rows)
        self.assertEqual(rows["every Parquet file leaving node 1's store is in the bucket, byte for byte"]["observed"],
                         "40 objects, 0 lost, 0 corrupt")
        self.assertEqual(rows["relish logs-search over the bucket answers"]["observed"],
                         "8 of 8 searches answered, the last with 107 log lines")

    def test_nothing_exported_fails(self):
        rows = self.gates(dict(searches=[dict(id="c0-search", clean=True, rows=1)]), "fast")
        self.assertEqual(rows["every Parquet file leaving node 1's store is in the bucket, byte for byte"]["verdict"],
                         "FAIL")

    def test_one_lost_file_or_failed_search_fails_its_row(self):
        state = dict(objects=40, lost=1, corrupt=0,
                     searches=[dict(id="c0-search", clean=False)] +
                              [dict(id=f"c{i}-search", clean=True, rows=1) for i in range(1, 8)])
        rows = self.gates(state)
        self.assertEqual({row["verdict"] for row in rows.values()}, {"FAIL"})

    def test_the_items_owed_follow_the_tier(self):
        self.assertEqual(s3().required({"tier": "final"}), {"feature:s3:search": 4})
        self.assertEqual(s3().required({"tier": "fast"}), {"feature:s3:search": 1})

    def test_on_probation(self):
        self.assertIs(s3().PROBATION, True)


class SearchAnswer(unittest.TestCase):
    def test_the_count_comes_from_the_first_row(self):
        self.assertEqual(s3().search_rows('{"n":12}\n'), 12)
        self.assertIsNone(s3().search_rows("(no results)\n"))
        self.assertIsNone(s3().search_rows("error: x\n"))


def bash(script):
    return subprocess.run(["bash", "-c", script], capture_output=True, text=True, timeout=120)


class Hooks(unittest.TestCase):
    """s3.sh's hooks with the harness's helpers stubbed."""

    def run_hooks(self, body, extra=""):
        with tempfile.TemporaryDirectory() as directory:
            evidence = Path(directory)
            (evidence / "metadata.json").write_text("{}")
            log = evidence / "log"
            log.touch()
            script = f"""set -euo pipefail
evidence={evidence}; repository={RELEASE.parent.parent}; feature_checks_dir={RELEASE / "soak_features"}
duration=60; quiet_tail=0; relish=relish
LOG={log}
vm=('' rb-a-1 rb-a-2 rb-a-3); down=('' 0 0 0)
meta() {{ echo "meta $1 $2" >> "$LOG"; }}
meta_get() {{ case $1 in s3_ports) echo "18000 18001 18002 18003 18004" ;; esac; }}
event() {{ echo "event $*" >> "$LOG"; }}
feature_done() {{ echo "done $*" >> "$LOG"; }}
feature_wait() {{ echo "$1"; }}
gsh() {{ echo "gsh $1" >> "$LOG"; }}
gsh_in() {{ echo "gsh_in $*" >> "$LOG"; cat > "$evidence/guest-$1.sh"; }}
say() {{ :; }}
. "{FEATURE_SH}"
{extra}
{body}
"""
            result = bash(script)
            files = {str(path.relative_to(evidence)): path.read_text(errors="replace")
                     for path in evidence.rglob("*") if path.is_file() and path.stat().st_size < 100_000}
            return result, log.read_text(), files

    def test_configure_sets_node_1s_log_export_to_the_bucket_and_no_other_node(self):
        result, log, files = self.run_hooks("""settings=()
for node in 3 2 1; do feature_s3_configure "$node"; done
printf '%s\\n' "${settings[@]}" > "$evidence/settings"
""", extra="""s3_server_ensure() { echo ensure >> "$LOG"; mkdir -p "$evidence/s3"; printf 'key\\nsecret\\n' > "$evidence/s3/.credentials"; }""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertEqual(files["settings"].splitlines(), ['logs.export_path="s3://soak-export/logs"'])
        guest = files["guest-1.sh"]
        self.assertIn("AWS_ENDPOINT=http://host.lima.internal:18000", guest)
        self.assertIn("AWS_ALLOW_HTTP=true", guest)
        self.assertIn("AWS_ACCESS_KEY_ID=key", guest)
        self.assertIn("/etc/systemd/system/reliaburger.service.d/soak-s3.conf", guest)
        self.assertIn("/var/lib/reliaburger/soak-export/logs.elsewhere", guest)
        self.assertIn("chmod 600", guest)
        # The guest must reach the server before anything is written.
        self.assertLess(guest.index("curl"), guest.index("cat > /etc/systemd"))
        self.assertNotIn("guest-2.sh", files)
        self.assertEqual(sum(line.startswith("meta deviations+") for line in log.splitlines()), 1)

    def test_a_node_that_cannot_reach_the_server_takes_back_what_it_wrote(self):
        result, _, files = self.run_hooks("""settings=()
feature_s3_configure 1 || echo refused""", extra="""s3_server_ensure() { mkdir -p "$evidence/s3"; printf 'k\\ns\\n' > "$evidence/s3/.credentials"; }
gsh_in() { cat > "$evidence/guest-$1.sh"; return 1; }""")
        self.assertEqual(result.stdout.strip(), "refused", result.stderr)
        guest = files["guest-1.sh"]
        self.assertIn("rm -f /etc/systemd/system/reliaburger.service.d/soak-s3.conf", guest)
        self.assertIn("rm -f /var/lib/reliaburger/soak-export/logs.elsewhere", guest)

    def test_the_core_export_check_leaves_out_a_kind_exported_elsewhere(self):
        # qualify-sustained.sh's guest export section skips a kind whose
        # .elsewhere marker this feature leaves on node 1, so the core
        # doesn't count node 1's logs as lost; this feature checks them.
        core = (RELEASE / "qualify-sustained.sh").read_text()
        section = core[core.index("section export"):core.index("GUEST", core.index("section export"))]
        self.assertIn('[ ! -e "/var/lib/reliaburger/soak-export/$kind.elsewhere" ] || continue', section)

    def test_the_cycle_searches_the_bucket_from_the_host_with_the_servers_credentials(self):
        result, log, files = self.run_hooks("feature_s3_cycle 3", extra="""s3_server_ensure() { mkdir -p "$evidence/s3"; printf 'key\\nsecret\\n' > "$evidence/s3/.credentials"; }
relish() { echo "relish $* AWS_ENDPOINT=$AWS_ENDPOINT AWS_ACCESS_KEY_ID=$AWS_ACCESS_KEY_ID AWS_ALLOW_HTTP=$AWS_ALLOW_HTTP" >> "$LOG"; echo '{"n":42}'; }
with_timeout() { shift; "$@"; }""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertIn('relish logs-search s3://soak-export/logs/rb-a-1 SELECT count(*) AS n FROM logs '
                      'AWS_ENDPOINT=http://127.0.0.1:18000 AWS_ACCESS_KEY_ID=key AWS_ALLOW_HTTP=true', log)
        self.assertIn("done s3 search c3", log)
        action = json.loads(files["s3/actions.jsonl"].splitlines()[0])
        self.assertEqual((action["kind"], action["outcome"], action["rows"]), ("search", "ok", 42))

    def test_a_search_that_fails_is_recorded_with_its_error(self):
        result, log, files = self.run_hooks("feature_s3_cycle 0 || echo failed", extra="""s3_server_ensure() { mkdir -p "$evidence/s3"; printf 'k\\ns\\n' > "$evidence/s3/.credentials"; }
relish() { echo "error: No suitable object store found for s3://soak-export/logs/rb-a-1" >&2; return 1; }
with_timeout() { shift; "$@"; }""")
        self.assertEqual(result.stdout.strip(), "failed", result.stderr)
        action = json.loads(files["s3/actions.jsonl"].splitlines()[0])
        self.assertEqual(action["outcome"], "failed")
        self.assertIn("No suitable object store", action["detail"])
        self.assertNotIn("done s3", log)

    def test_the_plan_owes_a_search_each_cycle(self):
        result, _, _ = self.run_hooks('for i in 0 1 2 3 4 5 6 7; do feature_s3_plan "$i"; done')
        self.assertEqual(result.stdout.split(), ["feature:s3:search"] * 8)

    def test_collect_lists_node_1s_store_then_the_bucket(self):
        result, log, files = self.run_hooks("""mkdir -p "$evidence/snap" "$evidence/s3"
feature_s3_collect "$evidence/snap" heavy""", extra="""s3_server_ensure() { echo ensure >> "$LOG"; }
gsh() { echo "gsh $1" >> "$LOG"; echo "src logs logs_1.parquet abc"; }
s3_helper() { echo "helper $1" >> "$LOG"; [ "$1" != inventory ] || cat "${@: -1}" > /dev/null; }""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        steps = [" ".join(line.split()[:2]) for line in log.splitlines()]
        self.assertLess(steps.index("gsh 1"), steps.index("helper inventory"))
        self.assertIn("snap/s3-server.json", files)

    def test_node_1_down_skips_the_inventory(self):
        result, log, files = self.run_hooks("""mkdir -p "$evidence/snap" "$evidence/s3"; down[1]=1
feature_s3_collect "$evidence/snap" settle""", extra="""s3_server_ensure() { :; }
s3_helper() { echo "helper $1" >> "$LOG"; }""")
        self.assertEqual(result.returncode, 0, result.stderr + log)
        self.assertNotIn("helper inventory", log)
        self.assertNotIn("gsh 1", log)

    def test_finish_stops_the_server_and_removes_its_data(self):
        result, log, files = self.run_hooks("""mkdir -p "$evidence/s3/data"; echo x > "$evidence/s3/data/object"
feature_s3_finish""", extra="""s3_service() { echo "service $*" >> "$LOG"; }""")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"service stop --dir", log)
        self.assertNotIn("s3/data/object", files)

    @unittest.skipUnless(shutil.which("shellcheck"), "shellcheck is not installed")
    def test_the_hooks_pass_shellcheck(self):
        result = subprocess.run(["shellcheck", "-x", str(FEATURE_SH)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stdout)


if __name__ == "__main__":
    unittest.main()
