"""The clean-machine restore lane (qualify-clean-restore.sh) and its helper
clean_restore.py: the byte-for-byte tree comparison, reading `relish
snapshot list --from` and `relish move status`, and a replacement machine's
node.toml."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest

import clean_restore

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "qualify-clean-restore.sh"


def line(path, mode, extra="-", uid=0, gid=0, size=0, links=1, inode=1, blocks=0, mtime=1700000000):
    return f"{path}\t{mode:x} {uid} {gid} {size} {links} {inode} {blocks} {mtime}\t{extra}"


def tree(*lines):
    return clean_restore.parse_tree("\n".join([line(".", 0o40755, links=3, inode=2), *lines]) + "\n")


FILE = 0o100644
DIRECTORY = 0o40755
LINK = 0o120777


class TreeTests(unittest.TestCase):
    def setUp(self):
        self.before = tree(
            line("./a", FILE, "sha256:aa", size=10, inode=11, blocks=8),
            line("./b", FILE, "sha256:aa", size=10, links=2, inode=12, blocks=8),
            line("./d", DIRECTORY, inode=13),
            line("./d/b", FILE, "sha256:aa", size=10, links=2, inode=12, blocks=8),
            line("./hole", FILE, "sha256:cc", size=10 * 1024 * 1024, inode=14, blocks=8),
            line("./l", LINK, "link:a", size=1, inode=15),
        )

    def renumbered(self):
        """The same tree as a restore leaves it: new inodes and block counts."""
        text = "\n".join([
            line(".", DIRECTORY, links=3, inode=900, mtime=1800000000),
            line("./a", FILE, "sha256:aa", size=10, inode=901, blocks=16),
            line("./b", FILE, "sha256:aa", size=10, links=2, inode=902, blocks=16),
            line("./d", DIRECTORY, inode=903, size=4096),
            line("./d/b", FILE, "sha256:aa", size=10, links=2, inode=902, blocks=16),
            line("./hole", FILE, "sha256:cc", size=10 * 1024 * 1024, inode=904, blocks=16),
            line("./l", LINK, "link:a", size=1, inode=905, mtime=1800000000),
        ])
        return clean_restore.parse_tree(text)

    def test_the_same_tree_on_another_filesystem_is_identical(self):
        self.assertEqual(clean_restore.compare_trees(self.before, self.renumbered()), [])

    def test_a_changed_byte_is_named(self):
        after = self.renumbered()
        after["./a"]["extra"] = "sha256:ab"
        self.assertEqual(clean_restore.compare_trees(self.before, after), ["./a: sha256:aa became sha256:ab"])

    def test_missing_and_extra_paths_are_named(self):
        after = self.renumbered()
        del after["./a"]
        after["./late.txt"] = dict(after["./b"], links=1, inode=999)
        problems = clean_restore.compare_trees(self.before, after)
        self.assertIn("./a: missing after the restore", problems)
        self.assertIn("./late.txt: not in the archived tree", problems)

    def test_mode_owner_and_time_changes_are_named(self):
        after = self.renumbered()
        after["./a"]["mode"] = 0o104755
        after["./a"]["uid"] = 70
        after["./d"]["mtime"] = 5
        problems = clean_restore.compare_trees(self.before, after)
        self.assertIn("./a: mode 0644 became 4755", problems)
        self.assertIn("./a: uid 0 became 70", problems)
        self.assertIn("./d: modified 1700000000 became 5", problems)

    def test_a_filled_hole_is_named(self):
        after = self.renumbered()
        after["./hole"]["blocks"] = 20480
        self.assertEqual(clean_restore.compare_trees(self.before, after), ["./hole: sparse became dense"])

    def test_a_hardlink_copied_as_two_files_is_named(self):
        after = self.renumbered()
        after["./b"].update(links=1)
        after["./d/b"].update(links=1, inode=950)
        problems = clean_restore.compare_trees(self.before, after)
        self.assertIn("./b: 2 links became 1", problems)
        self.assertIn("hardlinks ./b, ./d/b: no longer one file", problems)

    def test_a_symlink_followed_into_a_file_is_named(self):
        after = self.renumbered()
        after["./l"] = dict(after["./a"], inode=960)
        self.assertIn("./l: was a symlink, is a file", clean_restore.compare_trees(self.before, after))

    def test_a_listing_without_its_root_or_with_a_torn_line_is_refused(self):
        with self.assertRaises(ValueError):
            clean_restore.parse_tree(line("./a", FILE, "sha256:aa") + "\n")
        with self.assertRaises(ValueError):
            clean_restore.parse_tree(line(".", DIRECTORY) + "\n./a\t1 2\t-\n")

    def test_tree_compare_exits_1_naming_the_difference(self):
        with tempfile.TemporaryDirectory() as scratch:
            before, after = Path(scratch, "before"), Path(scratch, "after")
            before.write_text("\n".join([line(".", DIRECTORY), line("./a", FILE, "sha256:aa", size=1)]) + "\n")
            after.write_text("\n".join([line(".", DIRECTORY), line("./a", FILE, "sha256:ab", size=1)]) + "\n")
            run = subprocess.run(["python3", HERE / "clean_restore.py", "tree-compare", before, after],
                                 capture_output=True, text=True)
            self.assertEqual(run.returncode, 1)
            self.assertIn("./a: sha256:aa became sha256:ab", run.stdout)
            run = subprocess.run(["python3", HERE / "clean_restore.py", "tree-compare", before, before],
                                 capture_output=True, text=True)
            self.assertEqual(run.returncode, 0, run.stdout)
            self.assertIn("identical: 2 entries, 1 files, 1 bytes", run.stdout)


@unittest.skipUnless(shutil.which("sha256sum") and subprocess.run(
    ["stat", "-c", "%f", "."], capture_output=True).returncode == 0, "needs GNU or BusyBox stat and sha256sum")
class TreeScriptTests(unittest.TestCase):
    """The listing script itself, on a real tree (Linux, as in the container)."""

    def listing(self, root):
        run = subprocess.run(["sh", "-c", clean_restore.TREE_SCRIPT, "sh", root],
                             capture_output=True, text=True, check=True)
        return clean_restore.parse_tree(run.stdout)

    def test_a_copy_that_keeps_everything_compares_identical_and_a_lossy_one_does_not(self):
        with tempfile.TemporaryDirectory() as scratch:
            source = Path(scratch, "source")
            (source / "dir").mkdir(parents=True)
            (source / "lost+found").mkdir()
            Path(source, "dir", "file").write_bytes(os.urandom(5000))
            os.link(source / "dir" / "file", source / "hard")
            os.symlink("dir/file", source / "link")
            with open(source / "sparse", "wb") as sparse:
                sparse.seek(4 * 1024 * 1024)
                sparse.write(b"end")
            os.chmod(source / "dir" / "file", 0o640)
            os.utime(source / "dir" / "file", (1600000000, 1600000000))
            kept = Path(scratch, "kept")
            subprocess.run(["cp", "-a", "--sparse=always", source, kept], check=True)
            before = self.listing(source)
            self.assertNotIn("./lost+found", before)
            self.assertEqual(clean_restore.compare_trees(before, self.listing(kept)), [])
            lossy = Path(scratch, "lossy")
            subprocess.run(["cp", "-rL", "--sparse=never", source, lossy], check=True)
            problems = clean_restore.compare_trees(before, self.listing(lossy))
            self.assertIn("./link: was a symlink, is a file", problems)
            self.assertIn("./sparse: sparse became dense", problems)


def listing_row(created, volume="/data", node="rb-1", manifest="m", error=None):
    wrap = lambda text: {"untrusted": {"origin": "archive_manifest", "lines": [text]}}
    if error:
        return {"manifest": wrap(manifest), "error": {"code": error, "message": wrap("bad")}}
    return {"manifest": wrap(manifest), "created_at": created, "node": wrap(node),
            "volume_path": wrap(volume), "snapshot": wrap("s"), "archive_bytes": 42}


class ListingTests(unittest.TestCase):
    def test_the_newest_readable_archive_of_the_volume_wins(self):
        rows = [
            listing_row("2026-12-27T10:00:00Z", manifest="old"),
            listing_row("2026-12-27T10:05:00Z", manifest="other", volume="/other"),
            listing_row(None, manifest="broken", error="manifest_unreadable"),
            listing_row("2026-12-27T10:02:00Z", manifest="new"),
        ]
        found = clean_restore.newest_archive(rows, "/data")
        self.assertEqual(found[1:], ("new", "rb-1", 42))
        self.assertEqual(found[0], 1798365720)

    def test_an_envelope_is_read_and_nothing_found_is_none(self):
        self.assertIsNone(clean_restore.newest_archive({"ok": True, "data": []}, "/data"))
        with self.assertRaises(ValueError):
            clean_restore.newest_archive({"ok": True, "data": {}}, "/data")


def move(app, phase, requested=1000, restore=True, failure=None, move_id="m1"):
    record = {"id": move_id, "replica": {"app": {"namespace": "default", "name": app}, "ordinal": 0},
              "source": "old", "target": "new", "phase": phase, "requested_at_unix_ms": requested,
              "changed_at_unix_ms": requested + 5}
    if restore:
        record["restore"] = {"from": "s3://b/v", "archives": [], "home_off": "old"}
        if failure:
            record["restore"]["failure"] = failure
    return record


class PhaseTests(unittest.TestCase):
    def test_each_phase_is_stamped_when_first_seen(self):
        log = [
            "2000\t" + json.dumps({"moves": [move("db", "requested")]}),
            "3000\t" + json.dumps({"moves": [move("db", "prepared"), move("web", "requested", restore=False)]}),
            "4000\tnot json",
            "5000\t" + json.dumps({"moves": [move("db", "prepared")]}),
            "6000\t" + json.dumps({"ok": True, "data": {"moves": [move("db", "completed")]}}),
        ]
        found = clean_restore.restore_phases(log, "db")
        self.assertEqual(found["seen"], {"requested": 2000, "prepared": 3000, "completed": 6000})
        self.assertEqual(found["phase"], "completed")
        self.assertEqual(found["home_off"], "old")
        self.assertIsNone(clean_restore.restore_phases(log, "web"))

    def test_the_newest_restore_is_followed_and_its_failure_kept(self):
        log = ["1\t" + json.dumps({"moves": [move("db", "cancelled", requested=10, move_id="a"),
                                             move("db", "cancelled", requested=20, move_id="b",
                                                  failure="wrong_key")]})]
        found = clean_restore.restore_phases(log, "db")
        self.assertEqual((found["id"], found["failure"]), ("b", "wrong_key"))


TEMPLATE = """[node]
name = "rb-old-2"

[cluster]
name = "laptop"
join = ["192.168.104.3:9443"]

[network]
advertise_address = "192.168.104.4"

[security]
require_mtls = true
bootstrap_peers = [
    "192.168.104.3",
    "192.168.104.4",
]
master_key_path = "/etc/reliaburger/master.key"

[dns]
enabled = true
listen = "192.168.104.4:53"
"""


class TreeDigestTests(unittest.TestCase):
    """The digest has to agree with compare_trees, or the history would say
    that a tree changed when the lane says it didn't."""

    def same(self, before, after):
        equal = clean_restore.tree_digest(before)[0] == clean_restore.tree_digest(after)[0]
        self.assertEqual(equal, not clean_restore.compare_trees(before, after))
        return equal

    def test_what_belongs_to_the_filesystem_is_left_out(self):
        self.assertTrue(self.same(tree(line("./a", FILE, "sha256:1", size=4096, inode=7, blocks=8)),
                                  tree(line("./a", FILE, "sha256:1", size=4096, inode=9, blocks=16))))

    def test_everything_compared_changes_it(self):
        old = dict(extra="sha256:1", uid=0, gid=0, size=4096, blocks=8, mtime=1700000000)
        for change in (dict(extra="sha256:2"), dict(uid=1), dict(gid=1), dict(size=4095), dict(blocks=0), dict(mtime=1)):
            with self.subTest(change):
                self.assertFalse(self.same(tree(line("./a", FILE, **old)), tree(line("./a", FILE, **dict(old, **change)))))
        self.assertFalse(self.same(tree(line("./a", FILE, "sha256:1")), tree(line("./a", 0o100600, "sha256:1"))))
        self.assertFalse(self.same(tree(line("./a", FILE, "sha256:1")), tree(line("./b", FILE, "sha256:1"))))

    def test_hardlinks_count(self):
        linked = tree(line("./a", FILE, "sha256:1", links=2, inode=5), line("./b", FILE, "sha256:1", links=2, inode=5))
        apart = tree(line("./a", FILE, "sha256:1", links=2, inode=5), line("./b", FILE, "sha256:1", links=2, inode=6))
        self.assertFalse(self.same(linked, apart))

    def test_the_late_file_is_noted_apart(self):
        plain = tree(line("./a", FILE, "sha256:1"))
        late = tree(line("./a", FILE, "sha256:1"), line("./late.txt", FILE, "sha256:2"))
        self.assertEqual(clean_restore.tree_digest(plain), clean_restore.tree_digest(late))

    def test_the_apps_are_in_the_histories_words(self):
        rows = [{"namespace": "default", "app": "web", "state": "running", "desired": 2, "running": 1}]
        for listing in (rows, {"ok": True, "data": rows}):
            self.assertEqual(clean_restore.app_entries(listing), [{"namespace": "default", "app": "web", "wanted": 2}])


class NodeTomlTests(unittest.TestCase):
    def test_a_replacement_keeps_everything_but_its_name_and_addresses(self):
        text = clean_restore.replacement_node_toml(
            TEMPLATE, "rb-new-2", "192.168.104.9", ["192.168.104.8", "192.168.104.9"], join="192.168.104.8")
        parsed = tomllib.loads(text)
        self.assertEqual(parsed["node"]["name"], "rb-new-2")
        self.assertEqual(parsed["network"]["advertise_address"], "192.168.104.9")
        self.assertEqual(parsed["dns"]["listen"], "192.168.104.9:53")
        self.assertEqual(parsed["cluster"]["join"], ["192.168.104.8:9443"])
        self.assertEqual(parsed["security"]["bootstrap_peers"], ["192.168.104.8", "192.168.104.9"])
        self.assertEqual(parsed["security"]["master_key_path"], "/etc/reliaburger/master.key")

    def test_the_first_machine_joins_nobody(self):
        text = clean_restore.replacement_node_toml(TEMPLATE, "rb-old-1", "192.168.104.8", ["192.168.104.8"])
        self.assertEqual(tomllib.loads(text)["cluster"]["join"], [])


class ScriptTests(unittest.TestCase):
    def test_the_script_parses_and_refuses_bad_arguments(self):
        subprocess.run(["bash", "-n", SCRIPT], check=True)
        run = subprocess.run(["bash", SCRIPT, "--no-such-flag"], capture_output=True, text=True)
        self.assertEqual(run.returncode, 2)
        self.assertIn("usage:", run.stderr)

    def test_the_script_refuses_to_overwrite_a_record(self):
        with tempfile.TemporaryDirectory() as scratch:
            record = Path(scratch, "record.md")
            record.write_text("kept\n")
            run = subprocess.run(["bash", SCRIPT, "--record", record], capture_output=True, text=True)
            self.assertEqual(run.returncode, 2)
            self.assertIn("never overwritten", run.stderr)
            self.assertEqual(record.read_text(), "kept\n")

    def test_the_first_new_machine_gets_a_recovery_identity_not_a_kept_one(self):
        # #3308: the drill keeps no node identity. The operator mints one from
        # the root CA backup, and only recovery accepts it.
        text = SCRIPT.read_text()
        self.assertIn("council recovery-identity --root-backup", text)
        self.assertIn("--recovery-identity /etc/reliaburger/recovery-identity.pem", text)
        self.assertIn('rm -rf "$kept/security/identity"', text)
        self.assertNotIn("node.crt node.key", text)

    def test_help_prints_the_header(self):
        run = subprocess.run(["bash", SCRIPT, "--help"], capture_output=True, text=True)
        self.assertEqual(run.returncode, 0)
        self.assertIn("clean-machine restore", run.stdout)


if __name__ == "__main__":
    unittest.main()
