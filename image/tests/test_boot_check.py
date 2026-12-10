"""The boot check says why bun isn't healthy, not just that it isn't.

`image/mkosi.extra/usr/lib/reliaburger/boot-check` waits for bun's health
endpoint. When bun never answers, the serial console is all a CI boot test
keeps, and bun's own stderr goes to the journal. So the failure path prints
the tail of `reliaburger.service`'s journal to the console, where
`seeded-pair.sh` and the other QEMU tests record it.

A counted boot, a new OS version on trial, must have bun healthy and an IPv4
address within 150 s of the kernel starting, or it reboots, so two failed
tries fall back in minutes even on a Wyse 3040 (#2143, #2245). The 150 s run
from boot, not from when the check starts: the check no longer waits for the
network, so a version whose network never comes up still uses up its tries.
Any other boot gets 300 s from the check's start, needs no address, and
doesn't reboot. `BOOT_CHECK_EFIVARS` points the check at a stand-in for
`/sys/firmware/efi/efivars`, where systemd-boot says a boot is counted.

systemd-boot boots an entry with no tries left when the ESP has nothing
else, and counts that boot too (#2581): `+0-2` becomes `+0-3`, and
`LoaderBootCountPath` names it. That version has used up its tries, and
there's nothing to fall back to, so a reboot would only boot it again. The
check marks the boot failed and stays up, so the node can be looked at
instead of rebooting in a loop. What's out of tries is decided by the ESP,
which `BOOT_CHECK_ESP` stands in for: no other entry that's blessed or has
tries left. Not by this image's tries, since the version that staged the
entry chose them (0.3.0 to 0.3.2 gave three).

A failed try syncs the disks and reboots, but never waits for good: a stuck
disk leaves `sync` in the kernel, so the sync and systemctl get 10 s each,
then the check reboots through sysrq. `BOOT_CHECK_SYSRQ` stands in for
`/proc/sysrq-trigger`, and every run here sets it: the real one reboots the
machine running the tests.

The budget is counted in seconds since boot, not by the wall clock: a
machine with a flat RTC battery boots behind, and its first NTP sync jumps
the clock forward, which would otherwise use the budget up at once.
`BOOT_CHECK_UPTIME` points the check at a stand-in for `/proc/uptime`.

The test runs the script with stub `curl` (bun never answers, or answers
after `HEALTHY_AFTER` calls), `ip` (one global address, or none with
`NO_ADDRESS`), `sleep` (each call moves the stand-in uptime 10 s on, once the
check's background steps have returned or hung), `date` (each call jumps a
day, like a clock syncing),
`systemctl` (which logs its arguments; its reboot never returns with
`REBOOT_HANGS`), `sync` (which never returns with `SYNC_HANGS`) and
`journalctl`.

    python3 -m unittest discover -s image/tests -p 'test_boot_check.py'
"""

import os
import stat
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
# systemd-boot sets this EFI variable on every counted boot, even of an
# entry with no tries left (#2581).
COUNTED_VARIABLE = "LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f"
BOOT_CHECK = ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "reliaburger" / "boot-check"


def boot_count_path(entry):
    """`LoaderBootCountPath` as efivarfs shows it: four bytes of attributes,
    then the renamed entry's path in UTF-16, NUL-terminated."""
    path = f"\\EFI\\Linux\\{entry}"
    return b"\x06\x00\x00\x00" + (path + "\0").encode("utf-16-le")


def rebooted(calls):
    """Whether the check asked systemctl for a reboot of any kind."""
    return any(call.split()[:1] == ["reboot"] for call in calls)


def esp_with(stub_dir, entries):
    """A stand-in ESP whose EFI/Linux holds these entries."""
    esp = Path(stub_dir) / "esp"
    (esp / "EFI" / "Linux").mkdir(parents=True, exist_ok=True)
    for name in entries:
        (esp / "EFI" / "Linux" / name).write_bytes(b"")
    return esp


def run_script(argv, env, stub_dir):
    """Run the check with its output in files, not pipes: a command left
    running in the background would hold a pipe open, and the run would
    wait for it. The check must never reboot the machine running it."""
    assert env.get("BOOT_CHECK_SYSRQ", "").startswith(str(stub_dir)), "no stand-in for sysrq"
    out, err = Path(stub_dir) / "stdout", Path(stub_dir) / "stderr"
    with out.open("w") as stdout, err.open("w") as stderr:
        completed = subprocess.run(argv, env=env, stdout=stdout, stderr=stderr, timeout=30)
    return subprocess.CompletedProcess(argv, completed.returncode, out.read_text(),
                                       err.read_text())


def end_hung(stub_dir):
    """End the stand-ins for commands that never return, and wait for the
    check's background steps to mark each returned, so the stub directory
    can go."""
    pids = Path(stub_dir) / "hung.pids"
    if not pids.exists():
        return
    returned = lambda: len(list((Path(stub_dir) / "run").glob("*-returned")))
    expected = returned()
    for pid in pids.read_text().split():
        try:
            os.kill(int(pid), 15)
            expected += 1
        except ProcessLookupError:
            pass
    deadline = time.monotonic() + 5
    while returned() < expected and time.monotonic() < deadline:
        time.sleep(0.05)


# An update's second boot: systemd-boot renamed +2-0 to +1-1 before it.
SECOND_TRY = "reliaburger-os_2026.49.0+1-1.efi"
# The version the update came from, blessed, beside it on the ESP.
PREVIOUS = "reliaburger-os_2026.48.0.efi"
# A command that never returns, as one stuck in the kernel on a dead disk
# wouldn't. It records its pid so the test can end it, and keeps none of the
# check's files open.
HANG = 'echo $$ >> "$STUB_DIR/hung.pids"\nexec /bin/sleep 120 </dev/null >/dev/null 2>&1\n'

# With START_LATE, a step takes half a second, in real time, to start, as
# one can on a loaded host.
START_LATE = '[ -z "${START_LATE:-}" ] || /bin/sleep 0.5\n'

# Waits, in real time, until each step `bounded` runs in the background
# has returned or hung. Those steps are the check's children, other than
# this stub; one has hung once its command (its only child) is in
# hung.pids. A step that has only just been forked, or whose command is
# still running, hasn't settled. Gives up after 10 s, so a step that never
# settles fails the test instead of holding it up.
SETTLE = ('settled() {\n'
          '    ps -A -o pid= -o ppid= -o stat= | awk -v check="$PPID" -v me="$$" \\\n'
          '        -v hung="$(echo $(cat "$STUB_DIR/hung.pids" 2>/dev/null))" \'\n'
          '        BEGIN { split(hung, h); for (i in h) is_hung[h[i]] = 1 }\n'
          '        $3 ~ /^Z/ { next }\n'
          '        $2 == check && $1 != me { step[$1] = 1 }\n'
          '        { parent[$1] = $2 }\n'
          '        END {\n'
          '            for (p in parent) if (p in is_hung) done[parent[p]] = 1\n'
          '            for (s in step) if (!(s in done)) exit 1\n'
          '        }\'\n'
          '}\n'
          'tries=0\n'
          'until settled || [ "$tries" -ge 200 ]; do\n'
          '    /bin/sleep 0.05\n'
          '    tries=$((tries + 1))\n'
          'done\n')

STUBS = {
    # Refused, until the HEALTHY_AFTER-th call if that's set.
    "curl": 'n=$(( $(cat "$STUB_DIR/curls" 2>/dev/null || echo 0) + 1 ))\n'
            'echo "$n" > "$STUB_DIR/curls"\n'
            '[ -n "${HEALTHY_AFTER:-}" ] && [ "$n" -ge "$HEALTHY_AFTER" ] && exit 0\n'
            "exit 7\n",
    # A wall clock that jumps a day on every call: the check mustn't use it.
    "date": 'n=$(cat "$STUB_DIR/clock" 2>/dev/null || echo 1790000000)\n'
            'echo $((n + 86400)) > "$STUB_DIR/clock"\necho "$n"\n',
    # Each wait moves the uptime on 10 s, once the check's background
    # steps have settled. The 10 s go by at once here, so without that a
    # step still starting on a loaded host would lose its whole bound and
    # the check would go on without it (#2742, #2870).
    "sleep": SETTLE +
             'read -r up _ < "$STUB_DIR/uptime"\n'
             'echo "$((${up%.*} + 10)).25 0.00" > "$STUB_DIR/uptime"\n',
    # One global IPv4 address, unless NO_ADDRESS is set.
    "ip": '[ -n "${NO_ADDRESS:-}" ] && exit 0\n'
          'echo "2: enp1s0    inet 10.77.0.11/24 brd 10.77.0.255 scope global dynamic enp1s0"\n',
    # Both log to the same file, so the tests see their order.
    "systemctl": 'echo "$*" >> "$STUB_DIR/systemctl.log"\n'
                 'case "$1" in reboot) [ -n "${REBOOT_HANGS:-}" ] || exit 0 ;; *) exit 0 ;; esac\n'
                 + HANG,
    "sync": START_LATE + 'echo sync >> "$STUB_DIR/systemctl.log"\n'
            '[ -n "${SYNC_HANGS:-}" ] || exit 0\n' + HANG,
    "journalctl": 'case "$*" in\n'
                  '  *reliaburger.service*) echo "bun: timed out waiting for replicated API credentials" ;;\n'
                  "esac\n",
}


@unittest.skipUnless(Path("/usr/lib/os-release").exists(), "boot-check reads /usr/lib/os-release")
class BootCheckTests(unittest.TestCase):
    def run_boot_check(self, **options):
        """Run the check; return its result and what it asked systemctl."""
        with tempfile.TemporaryDirectory() as stub_dir:
            try:
                return self.run_in(stub_dir, **options)
            finally:
                end_hung(stub_dir)

    def run_in(self, stub_dir, counted=False, healthy_after=None, uptime_at_start=42,
               no_address=False, streaming=False, kmsg_out=None, entry=SECOND_TRY,
               count_bytes=None, others=(PREVIOUS,), sync_hangs=False, reboot_hangs=False,
               sysrq_out=None, esp_missing=False):
        """A counted boot's `LoaderBootCountPath` names `entry`, or holds
        `count_bytes` if they're given. The ESP holds `entry` and `others`.
        What the check wrote to sysrq goes in `sysrq_out`."""
        for name, body in STUBS.items():
            path = Path(stub_dir) / name
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(path.stat().st_mode | stat.S_IXUSR)
        efivars = Path(stub_dir) / "efivars"
        efivars.mkdir()
        if counted:
            if count_bytes is None:
                count_bytes = boot_count_path(entry)
            (efivars / COUNTED_VARIABLE).write_bytes(count_bytes)
        uptime = Path(stub_dir) / "uptime"
        uptime.write_text(f"{uptime_at_start}.17 80.03\n")
        run_dir = Path(stub_dir) / "run"
        if streaming:
            dropin = run_dir / "systemd" / "system" / "reliaburger-boot-check.service.d"
            dropin.mkdir(parents=True)
            (dropin / "50-netlog.conf").write_text("[Service]\nStandardOutput=kmsg\n")
        run_dir.mkdir(exist_ok=True)
        kmsg = Path(stub_dir) / "kmsg"
        kmsg.write_text("")
        esp = esp_with(stub_dir, [entry, *others])
        if esp_missing:
            esp = Path(stub_dir) / "no-esp"
        sysrq = Path(stub_dir) / "sysrq-trigger"
        env = dict(os.environ, PATH=f"{stub_dir}:{os.environ['PATH']}", STUB_DIR=stub_dir,
                   BOOT_CHECK_EFIVARS=str(efivars), BOOT_CHECK_UPTIME=str(uptime),
                   BOOT_CHECK_RUN=str(run_dir), BOOT_CHECK_KMSG=str(kmsg),
                   BOOT_CHECK_ESP=str(esp), BOOT_CHECK_SYSRQ=str(sysrq))
        if healthy_after is not None:
            env["HEALTHY_AFTER"] = str(healthy_after)
        if no_address:
            env["NO_ADDRESS"] = "1"
        if sync_hangs:
            env["SYNC_HANGS"] = "1"
        if reboot_hangs:
            env["REBOOT_HANGS"] = "1"
        result = run_script(["sh", str(BOOT_CHECK)], env, stub_dir)
        log = Path(stub_dir) / "systemctl.log"
        calls = log.read_text().splitlines() if log.exists() else []
        if kmsg_out is not None:
            kmsg_out.extend(kmsg.read_text().splitlines())
        if sysrq_out is not None and sysrq.exists():
            sysrq_out.append(sysrq.read_text())
        return result, calls

    def test_an_unhealthy_bun_fails_the_check_and_shows_buns_journal(self):
        result, _ = self.run_boot_check()
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("reliaburger: bun not healthy after 300 s", result.stdout)
        self.assertIn(
            "reliaburger: bun: bun: timed out waiting for replicated API credentials",
            result.stdout,
        )

    def test_an_uncounted_boot_waits_five_minutes_and_does_not_reboot(self):
        result, calls = self.run_boot_check()
        self.assertIn("reliaburger: bun not healthy after 300 s", result.stdout)
        self.assertFalse(rebooted(calls), calls)
        self.assertNotIn("counted boot failed", result.stdout)

    def test_a_counted_boot_gives_up_150_seconds_after_boot_then_reboots(self):
        result, calls = self.run_boot_check(counted=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("reliaburger: bun not healthy after 150 s", result.stdout)
        self.assertIn("reliaburger: counted boot failed, rebooting", result.stdout)
        self.assertTrue(rebooted(calls), calls)

    def test_a_failed_try_syncs_and_reboots_at_once(self):
        # The try has failed, and any shutdown could hold it up: once one
        # starts, the deadline's timer is stopped, an orderly one waits for
        # each unit in turn (bun 30 s, the rest 90 s), and even
        # `--force` waits 90 s for a process that ignores SIGTERM
        # (hung-check.sh --failing). So the check syncs the disks itself
        # and has systemctl reboot the kernel directly (#2143).
        sysrq = []
        result, calls = self.run_boot_check(counted=True, sysrq_out=sysrq)
        self.assertEqual(calls[-2:], ["sync", "reboot --force --force"], result.stdout)
        self.assertEqual([call for call in calls if call.startswith("reboot")],
                         ["reboot --force --force"])
        # The stub systemctl returns, as a reboot that failed would: sysrq
        # is the last resort.
        self.assertEqual(sysrq, ["b\n"])

    def test_a_sync_that_never_returns_doesn_t_hold_the_reboot_up(self):
        # A broken version's stuck disk leaves sync waiting in the kernel,
        # where nothing kills it. The try must still end, or it's never
        # used up and the node never falls back.
        sysrq = []
        result, calls = self.run_boot_check(counted=True, sync_hangs=True, sysrq_out=sysrq)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("reliaburger: sync hasn't returned after 10 s, rebooting anyway",
                      result.stdout)
        self.assertEqual(calls[-2:], ["sync", "reboot --force --force"])
        self.assertEqual(sysrq, ["b\n"])

    def test_a_reboot_stuck_in_its_own_sync_ends_through_sysrq(self):
        # systemctl syncs again before it calls reboot(2), and that sync
        # can hang too. sysrq reboots the kernel without syncing.
        sysrq = []
        result, calls = self.run_boot_check(counted=True, sync_hangs=True, reboot_hangs=True,
                                            sysrq_out=sysrq)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("reliaburger: systemctl hasn't rebooted after 10 s, rebooting through "
                      "sysrq", result.stdout)
        self.assertEqual(sysrq, ["b\n"])

    def test_a_clock_jumping_forward_leaves_a_counted_boot_its_budget(self):
        # bun answers on the third try, 20 s in, while the wall clock leaps
        # a day per reading. Timed by `date`, the budget would be gone at the
        # first leap and a good update would reboot and fall back.
        result, calls = self.run_boot_check(counted=True, healthy_after=5)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("reliaburger: bun healthy", result.stdout)
        self.assertFalse(rebooted(calls), calls)

    def test_a_slow_but_healthy_wyse_keeps_its_update(self):
        # The slowest healthy start we know, counted from the kernel: a Wyse
        # 3040 reaches the network about 66 s in (#2245's lab), then a LAN
        # with no NTP server spends the whole 30 s clock wait and bun takes
        # up to 38 s, so about 134 s. The check starts at 42 s of uptime;
        # each failed poll is two curls and a 10 s sleep, so the 21st curl
        # answers at 142 s.
        result, calls = self.run_boot_check(counted=True, healthy_after=21)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("reliaburger: bun healthy", result.stdout)
        self.assertFalse(rebooted(calls), calls)

    def test_a_bun_still_silent_150_seconds_after_boot_fails_the_try(self):
        # Answering at 152 s of uptime is too late for a counted boot.
        result, calls = self.run_boot_check(counted=True, healthy_after=23)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("reliaburger: bun not healthy after 150 s", result.stdout)
        self.assertTrue(rebooted(calls), calls)

    def test_a_counted_boot_with_no_network_address_fails_the_try(self):
        # bun answers on the node itself, but a version that breaks the
        # network would leave the node stranded off it: on trial, that's a
        # failed boot, so it falls back (#2245).
        result, calls = self.run_boot_check(counted=True, healthy_after=1, no_address=True)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("reliaburger: no IPv4 address after 150 s", result.stdout)
        self.assertNotIn("reliaburger: bun healthy", result.stdout)
        self.assertTrue(rebooted(calls), calls)

    def test_an_uncounted_boot_with_no_address_still_reports_bun_healthy(self):
        # Nothing falls back from an ordinary boot, and an unplugged cable
        # isn't the OS's fault.
        result, calls = self.run_boot_check(healthy_after=1, no_address=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("reliaburger: bun healthy", result.stdout)
        self.assertFalse(rebooted(calls), calls)

    def test_a_streaming_boot_sends_the_check_s_lines_through_the_kernel_log(self):
        # The check starts before reliaburger-netlog, so the drop-in netlog
        # writes can't reach it; it writes to /dev/kmsg itself once the
        # drop-in is there, and not to the console too, or the screen shows
        # each line twice.
        kmsg = []
        result, calls = self.run_boot_check(counted=True, streaming=True, kmsg_out=kmsg)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("bun not healthy", result.stdout)
        self.assertIn("<6>reliaburger-boot-check: reliaburger: bun not healthy after 150 s on OS",
                      "\n".join(kmsg))
        self.assertIn("<6>reliaburger-boot-check: reliaburger: counted boot failed, rebooting",
                      "\n".join(kmsg))
        self.assertTrue(rebooted(calls), calls)

    def test_a_boot_that_isn_t_streaming_keeps_the_check_on_the_console(self):
        kmsg = []
        result, _ = self.run_boot_check(counted=True, healthy_after=1, kmsg_out=kmsg)
        self.assertIn("reliaburger: bun healthy", result.stdout)
        self.assertEqual(kmsg, [])

    def test_a_check_that_starts_past_the_budget_still_looks_once(self):
        # A boot slow to reach the check (a long fsck, say) gets one look at
        # bun before the budget, already spent, fails it.
        result, calls = self.run_boot_check(counted=True, healthy_after=1, uptime_at_start=160)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("reliaburger: bun healthy", result.stdout)
        result, calls = self.run_boot_check(counted=True, uptime_at_start=160)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertTrue(rebooted(calls), calls)

    def test_a_boot_with_no_tries_left_is_marked_failed_and_does_not_reboot(self):
        # Both versions bad, or the only one there: systemd-boot booted the
        # entry anyway and counted it (+0-3). Rebooting would boot it again.
        result, calls = self.run_boot_check(counted=True, entry="reliaburger-os_2026.49.0+0-3.efi",
                                            others=())
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("reliaburger: OS ", result.stdout)
        self.assertIn(" is out of tries (reliaburger-os_2026.49.0+0-3.efi), and systemd-boot had "
                      "no other version to boot: this boot failed, and the node stays up "
                      "without rebooting", result.stdout)
        self.assertEqual(calls, [])

    def test_a_boot_with_no_tries_left_doesn_t_wait_for_bun(self):
        # It has failed whatever bun does: blessing it would make a version
        # that failed both its tries the good one.
        result, calls = self.run_boot_check(counted=True, healthy_after=1,
                                            entry="reliaburger-os_2026.49.0+0-5.efi", others=())
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertNotIn("bun healthy", result.stdout)
        self.assertEqual(calls, [])

    def test_the_last_try_still_reboots_so_systemd_boot_can_fall_back(self):
        # +1-1 became +0-2 for the last of the two tries: tries left before
        # it, and the previous version is there to fall back to.
        result, calls = self.run_boot_check(counted=True, entry="reliaburger-os_2026.49.0+0-2.efi")
        self.assertIn("reliaburger: counted boot failed, rebooting", result.stdout)
        self.assertTrue(rebooted(calls), calls)

    def test_an_update_staged_with_three_tries_gets_its_third(self):
        # 0.3.0 to 0.3.2 staged an update with three tries (+3-0), so its
        # third reads +0-3: a real try, with the old version beside it to
        # fall back to. It must reboot if it fails, whatever this image
        # gives an update, or the node stays up on a broken version.
        result, calls = self.run_boot_check(counted=True, entry="reliaburger-os_2026.50.0+0-3.efi",
                                            others=("reliaburger-os_2026.47.0.efi",))
        self.assertNotIn("is out of tries", result.stdout)
        self.assertIn("reliaburger: bun not healthy after 150 s", result.stdout)
        self.assertIn("reliaburger: counted boot failed, rebooting", result.stdout)
        self.assertTrue(rebooted(calls), calls)

    def test_an_entry_with_none_left_and_nothing_else_is_out_of_tries_however_many_it_had(self):
        # An entry staged with more tries than this image gives (+5-0) ends
        # at +0-5, then +0-6. With nothing else on the ESP, rebooting would
        # boot it again: the #2581 loop.
        for entry in ("reliaburger-os_2026.50.0+0-5.efi", "reliaburger-os_2026.50.0+0-2.efi"):
            with self.subTest(entry=entry):
                result, calls = self.run_boot_check(counted=True, entry=entry, others=())
                self.assertIn(f" is out of tries ({entry})", result.stdout)
                self.assertEqual(calls, [])

    def test_another_entry_with_no_tries_left_is_nothing_to_fall_back_to(self):
        # Both versions bad: systemd-boot sorts both last and boots the
        # newer, so a reboot would boot it again.
        for other in ("reliaburger-os_2026.48.0+0-2.efi", "reliaburger-os_2026.48.0+0.efi"):
            with self.subTest(other=other):
                result, calls = self.run_boot_check(
                    counted=True, entry="reliaburger-os_2026.49.0+0-3.efi", others=(other,))
                self.assertIn(" is out of tries", result.stdout)
                self.assertEqual(calls, [])

    def test_an_esp_it_can_t_list_is_a_try(self):
        # Rebooting is the side that falls back if it can.
        result, calls = self.run_boot_check(counted=True, entry="reliaburger-os_2026.49.0+0-3.efi",
                                            others=(), esp_missing=True)
        self.assertNotIn("is out of tries", result.stdout)
        self.assertTrue(rebooted(calls), calls)

    def test_a_count_it_can_t_read_is_still_a_counted_boot(self):
        # Falling back is the safe side: a failed try reboots.
        for count_bytes in (b"", b"\x06\x00\x00\x00", boot_count_path("rb.efi")):
            with self.subTest(count_bytes=count_bytes):
                result, calls = self.run_boot_check(counted=True, count_bytes=count_bytes)
                self.assertIn("reliaburger: bun not healthy after 150 s", result.stdout)
                self.assertTrue(rebooted(calls), calls)


class BootCheckUnitTests(unittest.TestCase):
    """The unit, which runs everywhere (no os-release needed)."""

    def test_the_unit_drops_the_test_override_from_the_manager_s_environment(self):
        # BOOT_CHECK_EFIVARS is the tests' way to fake a counted boot. A
        # value inherited from the service manager (systemd.setenv=, or a
        # DefaultEnvironment= drop-in in /etc) would let a node decide its
        # own boots were never counted, so a bad update would never fall
        # back. A frozen BOOT_CHECK_UPTIME would keep the check waiting for
        # good. The unit unsets both before the script runs.
        unit = (ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "systemd" / "system"
                / "reliaburger-boot-check.service").read_text()
        service = unit.split("[Service]", 1)[1].split("\n[", 1)[0]
        self.assertIn("\nUnsetEnvironment=BOOT_CHECK_EFIVARS BOOT_CHECK_UPTIME BOOT_CHECK_RUN "
                      "BOOT_CHECK_KMSG BOOT_CHECK_ESP BOOT_CHECK_SYSRQ\n", service)

    def test_the_check_never_waits_for_the_network(self):
        # Ordered after the network, a version whose network never came up
        # never started the check, so it never failed its tries or fell
        # back; and every try waited for the network first, which made the
        # Wyse's fallback 11 min 38 s (#2245, #2143). bun still waits for
        # the network itself; the check only has to be running.
        unit = (ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "systemd" / "system"
                / "reliaburger-boot-check.service").read_text()
        head = unit.split("[Service]", 1)[0]
        ordering = [line.split("=", 1)[1].split() for line in head.splitlines()
                    if line.startswith(("After=", "Requires=", "BindsTo="))]
        ordered_after = [name for names in ordering for name in names]
        for network in ("network-online.target", "network.target",
                        "systemd-networkd-wait-online.service", "reliaburger-netlog.service",
                        "reliaburger-time-wait.service"):
            self.assertNotIn(network, ordered_after)

    def test_the_check_doesn_t_judge_tries_by_its_own_transfer(self):
        # The entry's tries came from the version that staged it, which
        # may have given more or fewer than this image does: out of tries
        # is what the ESP says (#2581).
        self.assertNotRegex(BOOT_CHECK.read_text(), r"\ntries=\d+\n")

if __name__ == "__main__":
    unittest.main()
