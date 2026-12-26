"""The power-cut and reboot driver makes the disposable VM right, runs every lane and never touches the development VM.

`qualify-power-cut-reboot.sh` is release gate step 5 in one command. These
tests run it against a fake `limactl` and stub lane scripts in a throwaway Git
repository, so they check the driver's own decisions: which arguments it
refuses, which VM it creates and from what, the lane order, stopping on the
first failure, the summary's rule-of-three bounds and the clean-up. The lanes
themselves only run on a real VM (docs/releasing.md, step 5).

The lanes build their test binaries in the guest. `GuestBuildLinkerTests`
checks that each of them sources `guest-rust-lld.sh` before its build, and
runs that snippet with a fake `uname` and `rustc` to check when it picks
rustup's rust-lld (#3198). `GuestBuildToolchainTests` checks that each of
them first sources `guest-rust-toolchain.sh`, that the compiler it pins is the
one release builds pin, and, with a fake `rustup`, `rustc` and `cargo`, when
it installs that compiler and what it prints (#3201).
"""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import textwrap
import unittest

HERE = Path(__file__).resolve().parent
DRIVER = HERE / "qualify-power-cut-reboot.sh"
TEMPLATE = HERE / "power-cut-vm.yaml"
SIX_GIB = 6 * 1024 ** 3
LINKER_SNIPPET = HERE / "guest-rust-lld.sh"
TOOLCHAIN_SNIPPET = HERE / "guest-rust-toolchain.sh"
BUILD_WORKFLOW = HERE.parents[1] / ".github" / "workflows" / "build.yml"
LANES = ["qualify-storage-power-cut.sh", "qualify-oci-reboot.sh", "qualify-discovery-reboot.sh"]
LINKER_VARIABLE = "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"

# A fake limactl: it logs every call, keeps the YAML it was asked to create a
# VM from, lists FAKE_VMS, and answers the driver's guest check with facts
# the test can spoil one at a time.
FAKE_LIMACTL = textwrap.dedent("""\
    #!/usr/bin/env python3
    import json, os, shutil, sys
    arguments = sys.argv[1:]
    with open(os.environ["FAKE_LIMA_LOG"], "a") as log:
        log.write(json.dumps(arguments) + "\\n")
    if arguments[:1] == ["--version"]:
        print("limactl version 2.1.0")
    elif arguments[:1] == ["list"]:
        for name in os.environ.get("FAKE_VMS", "").split():
            print(name)
    elif arguments[:1] == ["create"]:
        shutil.copy(arguments[-1], os.environ["FAKE_LIMA_CREATED"])
    elif arguments[:1] == ["shell"]:
        sys.stdin.read()
        worktree = arguments[-1]
        facts = {
            "swap_bytes": os.environ.get("FAKE_SWAP_BYTES", str(6 * 1024 ** 3 - 4096)),
            "writable": os.environ.get("FAKE_WRITABLE", "no"),
            "options": os.environ.get("FAKE_OPTIONS", "ro,relatime"),
            "cpus": os.environ.get("FAKE_CPUS", "4"),
            "source": "yes",
            "cargo": "yes",
            "kernel": "6.8.0-142-generic",
        }
        for key, value in facts.items():
            print(f"{key}={value}")
        for mount in os.environ.get("FAKE_MOUNTS", worktree).split(":"):
            print(f"mount={mount}")
    """)

# Stub lanes: each logs its name and arguments, and fails on the call
# FAKE_FAIL names (`LANE:CALL`, counting from 1).
STUB_PRELUDE = textwrap.dedent("""\
    #!/usr/bin/env bash
    set -euo pipefail
    should_fail() {
        local lane=$1 calls
        shift
        echo "$lane $*" >> "$FAKE_LANE_LOG"
        calls=$(grep -c "^$lane " "$FAKE_LANE_LOG")
        [[ ${FAKE_FAIL:-} == "$lane:$calls" ]]
    }
    """)

STUB_STORAGE = STUB_PRELUDE + textwrap.dedent("""\
    fixture= iterations= record=
    while [[ $# -gt 0 ]]; do
        case $1 in
            --fixture) fixture=$2 ;;
            --iterations) iterations=$2 ;;
            --record) record=$2 ;;
        esac
        shift 2
    done
    printf '# Storage power-cut qualification: %s\\n\\n' "$fixture" > "$record"
    if should_fail "storage-$fixture" "--fixture $fixture --iterations $iterations"; then
        printf '| 1 | 3 | `/var/tmp/x` | FAIL | see `/tmp/e/1` |\\n' >> "$record"
        printf '\\n0 of %s iterations passed before the first failure.\\n' "$iterations" >> "$record"
        echo "FAIL: iteration 1" >&2
        exit 1
    fi
    for ((i = 1; i <= iterations; i++)); do
        result=PASS
        [[ ${FAKE_RETRIED:-} != "$fixture:$i" ]] || result='PASS (VM start retried)'
        printf '| %s | 3 | `/var/tmp/x` | %s | `{}` |\\n' "$i" "$result" >> "$record"
    done
    printf '\\n%s of %s iterations passed.\\n' "$iterations" "$iterations" >> "$record"
    echo "PASS: $iterations power cuts"
    """)

STUB_REBOOT = STUB_PRELUDE + textwrap.dedent("""\
    lane=$(basename "$0" .sh)
    lane=${lane#qualify-}
    if should_fail "$lane" "$*"; then
        echo "thread 'main' panicked: lost a hold"
        exit 1
    fi
    echo "test result: ok. 1 passed"
    echo "verified boot: 1234"
    echo "PASS: $lane"
    """)


def git(*arguments, cwd):
    return subprocess.run(["git", *arguments], cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class PowerCutRebootTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        # The driver mounts real paths in the VM, so compare resolved ones.
        self.root = Path(os.path.realpath(temp.name))
        self.repository = self.root / "repository"
        release = self.repository / "scripts" / "release"
        release.mkdir(parents=True)
        shutil.copy(DRIVER, release / DRIVER.name)
        shutil.copy(TEMPLATE, release / TEMPLATE.name)
        for name, body in [("qualify-storage-power-cut.sh", STUB_STORAGE),
                           ("qualify-oci-reboot.sh", STUB_REBOOT),
                           ("qualify-discovery-reboot.sh", STUB_REBOOT)]:
            (release / name).write_text(body)
        for path in release.iterdir():
            path.chmod(0o755)
        self.environment = dict(
            os.environ,
            GIT_AUTHOR_NAME="Test", GIT_AUTHOR_EMAIL="test@example.com",
            GIT_COMMITTER_NAME="Test", GIT_COMMITTER_EMAIL="test@example.com",
            GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
        git("init", "-q", cwd=self.repository)
        subprocess.run(["git", "add", "."], cwd=self.repository, check=True, env=self.environment)
        subprocess.run(["git", "commit", "-qm", "candidate"], cwd=self.repository, check=True,
                       env=self.environment)
        self.commit = git("rev-parse", "HEAD", cwd=self.repository)
        self.short = self.commit[:8]
        self.vm = f"rb-pcut-{self.short}"
        self.temporary = self.root / "tmp"
        self.temporary.mkdir()
        self.worktree = self.temporary / f"reliaburger-pcut-{self.short}"
        bin_directory = self.root / "bin"
        bin_directory.mkdir()
        (bin_directory / "limactl").write_text(FAKE_LIMACTL)
        (bin_directory / "limactl").chmod(0o755)
        self.lima_log = self.root / "lima.log"
        self.lane_log = self.root / "lanes.log"
        self.created = self.root / "created.yaml"
        self.records = self.root / "records" / "2026-10-17-power-cut-reboot"
        self.records.parent.mkdir()
        self.environment.update(
            PATH=f"{bin_directory}{os.pathsep}{os.environ['PATH']}",
            TMPDIR=str(self.temporary),
            FAKE_LIMA_LOG=str(self.lima_log), FAKE_LIMA_CREATED=str(self.created),
            FAKE_LANE_LOG=str(self.lane_log))

    def run_driver(self, *arguments, **environment):
        command = [str(self.repository / "scripts" / "release" / DRIVER.name), *arguments]
        return subprocess.run(command, cwd=self.root, capture_output=True, text=True,
                              env=dict(self.environment, **environment), timeout=120)

    def standard(self, iterations="2", *extra, **environment):
        return self.run_driver("--commit", self.commit, "--iterations", iterations,
                               "--record-dir", str(self.records), *extra, **environment)

    def lima_calls(self):
        if not self.lima_log.exists():
            return []
        return [json.loads(line) for line in self.lima_log.read_text().splitlines()]

    def lanes(self):
        if not self.lane_log.exists():
            return []
        return [line.split()[0] for line in self.lane_log.read_text().splitlines()]

    def summary(self):
        return Path(f"{self.records}.md").read_text()

    def row(self, lane_command):
        """The summary row whose command names this lane, split into cells."""
        for line in self.summary().splitlines():
            if lane_command in line:
                return [cell.strip() for cell in line.strip("|").split("|")]
        self.fail(f"no summary row for {lane_command}")

    def assert_cleaned_up(self):
        self.assertIn(["delete", "--force", self.vm], self.lima_calls())
        self.assertFalse(self.worktree.exists(), "the worktree outlived the run")

    # Arguments

    def test_missing_or_malformed_arguments_are_usage_errors(self):
        for arguments in [(),
                          ("--commit", "HEAD", "--iterations", "2"),
                          ("--commit", "HEAD", "--record-dir", "x"),
                          ("--iterations", "2", "--record-dir", "x"),
                          ("--commit", "HEAD", "--iterations", "0", "--record-dir", "x"),
                          ("--commit", "HEAD", "--iterations", "ten", "--record-dir", "x"),
                          ("--commit", "HEAD", "--iterations", "2", "--record-dir", "x", "--bogus", "y"),
                          ("--commit", "HEAD", "--iterations", "2", "--record-dir")]:
            with self.subTest(arguments=arguments):
                self.assertEqual(self.run_driver(*arguments).returncode, 2)
        self.assertEqual(self.lima_calls(), [])

    def test_unknown_commit_is_refused_before_any_vm(self):
        result = self.standard("2", "--commit", "0" * 40)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("commit", result.stderr)
        self.assertEqual(self.lima_calls(), [])

    def test_existing_record_directory_is_never_overwritten(self):
        self.records.mkdir()
        self.assertEqual(self.standard().returncode, 2)
        self.assertEqual(self.lima_calls(), [])

    # Never the development VM, never a VM it didn't make

    def test_refuses_the_development_vm_without_calling_limactl(self):
        result = self.standard("2", "--vm", "reliaburger-test")
        self.assertEqual(result.returncode, 2)
        self.assertIn("reliaburger-test", result.stderr)
        self.assertEqual(self.lima_calls(), [])
        self.assertEqual(self.lanes(), [])

    def test_refuses_a_vm_that_already_exists(self):
        result = self.standard(FAKE_VMS=f"reliaburger-test {self.vm}")
        self.assertEqual(result.returncode, 2)
        self.assertIn("already exists", result.stderr)
        self.assertFalse(any(call[0] in ("create", "delete", "stop") for call in self.lima_calls()))
        self.assertEqual(self.lanes(), [])

    # The checkout

    def test_refuses_a_dirty_worktree(self):
        git("worktree", "add", "-q", "--detach", str(self.worktree), self.commit, cwd=self.repository)
        (self.worktree / "stray.txt").write_text("not in the candidate\n")
        result = self.standard("2", "--worktree", str(self.worktree))
        self.assertEqual(result.returncode, 2)
        self.assertIn("dirty", result.stderr)
        self.assertFalse(any(call[0] == "create" for call in self.lima_calls()))
        self.assertTrue((self.worktree / "stray.txt").exists(), "deleted a worktree it didn't make")

    def test_refuses_a_worktree_at_another_commit(self):
        git("worktree", "add", "-q", "--detach", str(self.worktree), self.commit, cwd=self.repository)
        (self.worktree / "next.txt").write_text("next\n")
        subprocess.run(["git", "add", "next.txt"], cwd=self.worktree, check=True, env=self.environment)
        subprocess.run(["git", "commit", "-qm", "next"], cwd=self.worktree, check=True, env=self.environment)
        result = self.standard("2", "--worktree", str(self.worktree))
        self.assertEqual(result.returncode, 2)
        self.assertIn(self.commit, result.stderr)
        self.assertFalse(any(call[0] == "create" for call in self.lima_calls()))

    def test_reuses_a_clean_worktree_at_the_commit_and_keeps_it(self):
        git("worktree", "add", "-q", "--detach", str(self.worktree), self.commit, cwd=self.repository)
        result = self.standard("1", "--worktree", str(self.worktree))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(self.worktree.exists(), "deleted a worktree it didn't make")

    # The VM

    def test_creates_the_vm_from_the_template_with_only_the_checkout_mounted_read_only(self):
        result = self.standard()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.lima_calls()
        create = next(call for call in calls if call[0] == "create")
        self.assertEqual(create[:-1], ["create", "--tty=false", "--name", self.vm])
        self.assertIn(["start", "--tty=false", self.vm], calls)
        created = self.created.read_text()
        self.assertNotIn("__WORKTREE__", created)
        self.assertEqual(re.findall(r'(?m)^- location: "(.*)"\n  writable: (\w+)', created),
                         [(str(self.worktree), "false")])
        self.assertEqual(created, TEMPLATE.read_text().replace("__WORKTREE__", str(self.worktree)))
        # The guest is checked against the same checkout.
        shells = [call for call in calls if call[0] == "shell"]
        self.assertEqual(shells[0][:4], ["shell", "--workdir", "/", self.vm])
        self.assertEqual(shells[0][-1], str(self.worktree))

    def test_template_sizes_the_vm_like_the_release_gate_asks(self):
        template = TEMPLATE.read_text()
        self.assertRegex(template, r"(?m)^cpus: 4$")
        self.assertRegex(template, r'(?m)^memory: "6GiB"$')
        self.assertRegex(template, r'(?m)^disk: "40GiB"$')
        self.assertRegex(template, r"fallocate -l 6G /swapfile")
        self.assertEqual(re.findall(r"(?m)^- location: \"(.*)\"\n  writable: (\w+)", template),
                         [("__WORKTREE__", "false")])
        self.assertNotRegex(template, r"writable: true")

    def test_guest_checks_stop_the_run_before_any_lane(self):
        for name, environment in [("no swap", dict(FAKE_SWAP_BYTES="0")),
                                  ("too little swap", dict(FAKE_SWAP_BYTES=str(2 * 1024 ** 3))),
                                  ("writable checkout", dict(FAKE_WRITABLE="yes")),
                                  ("read-write mount", dict(FAKE_OPTIONS="rw,relatime")),
                                  ("another mount", dict(FAKE_MOUNTS=f"{self.worktree}:/Users")),
                                  ("two vCPUs", dict(FAKE_CPUS="2"))]:
            with self.subTest(name):
                for path in (self.lima_log, self.lane_log):
                    path.unlink(missing_ok=True)
                result = self.standard(**environment)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(self.lanes(), [])
                self.assert_cleaned_up()
                self.assertFalse(self.records.exists())

    # The lanes

    def test_runs_every_lane_in_order_with_its_iterations(self):
        result = self.standard("3")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.lanes(),
                         ["storage-exporter", "storage-leases", "storage-backups"]
                         + ["oci-reboot"] * 3 + ["discovery-reboot"] * 3)
        storage = [line for line in self.lane_log.read_text().splitlines() if line.startswith("storage-")]
        for line in storage:
            self.assertIn("--iterations 3", line)
        oci = [line for line in self.lane_log.read_text().splitlines() if line.startswith("oci-reboot")]
        self.assertEqual(oci, [f"oci-reboot --vm {self.vm}"] * 3)
        for name in ["power-cut-exporter.md", "power-cut-leases.md", "power-cut-backups.md",
                     "oci-reboot.md", "discovery-reboot.md"]:
            self.assertTrue((self.records / name).exists(), name)
        reboots = (self.records / "oci-reboot.md").read_text()
        self.assertEqual(re.findall(r"(?m)^## Iteration (\d+)$", reboots), ["1", "2", "3"])
        self.assertIn("PASS: oci-reboot", reboots)
        self.assert_cleaned_up()

    def test_summary_gives_each_lane_its_rule_of_three_bound(self):
        for iterations, bound in [("10", "< 30%"), ("25", "< 12%"), ("7", "< 42.9%"), ("1", "< 100%")]:
            with self.subTest(iterations=iterations):
                shutil.rmtree(self.records, ignore_errors=True)
                Path(f"{self.records}.md").unlink(missing_ok=True)
                self.assertEqual(self.standard(iterations).returncode, 0)
                for lane in ["--fixture exporter", "--fixture leases", "--fixture backups",
                             "qualify-oci-reboot.sh", "qualify-discovery-reboot.sh"]:
                    cells = self.row(lane)
                    self.assertEqual(cells[3:6], [iterations, "0", bound], lane)
                self.assertIn(self.commit, self.summary())
                self.assertIn(self.vm, self.summary())
                self.assertIn("Result: every lane passed", self.summary())
                # Links point into the record directory, next to the summary.
                self.assertIn(f"]({self.records.name}/oci-reboot.md)", self.summary())

    def test_summary_counts_vm_start_retries(self):
        result = self.standard("3", FAKE_RETRIED="leases:2")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("1 iteration needed the VM start retry", self.summary())

    def test_stops_at_the_first_reboot_failure_and_keeps_the_evidence(self):
        result = self.standard("3", FAKE_FAIL="oci-reboot:2")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.lanes(),
                         ["storage-exporter", "storage-leases", "storage-backups", "oci-reboot", "oci-reboot"])
        self.assertEqual(self.row("qualify-oci-reboot.sh")[3:6], ["2", "1", "failed"])
        self.assertEqual(self.row("qualify-discovery-reboot.sh")[3:6], ["0", "-", "not run"])
        self.assertIn("Result: FAIL", self.summary())
        self.assertIn("lost a hold", (self.records / "oci-reboot.md").read_text())
        # A failure is a release blocker: the VM and checkout stay for diagnosis.
        self.assertFalse(any(call[0] == "delete" for call in self.lima_calls()))
        self.assertTrue(self.worktree.exists())
        self.assertIn(f"limactl delete --force {self.vm}", result.stderr)

    def test_stops_at_the_first_storage_failure(self):
        result = self.standard("3", FAKE_FAIL="storage-leases:1")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.lanes(), ["storage-exporter", "storage-leases"])
        self.assertEqual(self.row("--fixture leases")[3:6], ["1", "1", "failed"])
        self.assertEqual(self.row("--fixture backups")[3:6], ["0", "-", "not run"])

    def test_keep_leaves_the_vm_and_worktree(self):
        result = self.standard("1", "--keep")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(call[0] == "delete" for call in self.lima_calls()))
        self.assertTrue(self.worktree.exists())

    def test_never_names_the_development_vm_to_limactl(self):
        self.assertEqual(self.standard("2").returncode, 0)
        shutil.rmtree(self.records)
        Path(f"{self.records}.md").unlink()
        self.lane_log.unlink()
        self.assertEqual(self.standard("2", FAKE_FAIL="discovery-reboot:1").returncode, 1)
        for call in self.lima_calls():
            self.assertNotIn("reliaburger-test", call)


class GuestBuildLinkerTests(unittest.TestCase):
    """The guest builds link with rustup's rust-lld on arm64 Linux (#3198).

    GNU ld was killed for memory linking `bun` in the 6 GiB guest; rust-lld
    links it in far less.
    """

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(os.path.realpath(temp.name))
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.sysroot = self.root / "sysroot"
        self.gcc_ld = self.sysroot / "lib/rustlib/aarch64-unknown-linux-gnu/bin/gcc-ld"
        self.gcc_ld.mkdir(parents=True)
        self.script(self.bin / "rustc", f'[ "$1 $2" = "--print sysroot" ] && echo "{self.sysroot}"')
        self.host("Linux", "aarch64")

    def script(self, path, body):
        path.write_text("#!/bin/sh\n" + body + "\n")
        path.chmod(0o755)

    def host(self, system, machine):
        self.script(self.bin / "uname",
                    f'case "$1" in -s) echo {system};; -m) echo {machine};; *) echo {system};; esac')

    def toolchain_has_rust_lld(self):
        self.script(self.gcc_ld / "ld.lld", 'echo "LLD 21.1.0 (compatible with GNU linkers)"')

    def source(self, **environment):
        """Source the snippet the way the lanes do, and return (flags, output)."""
        env = {key: value for key, value in os.environ.items() if key not in (LINKER_VARIABLE, "RUSTFLAGS")}
        env.update(environment, PATH=f"{self.bin}{os.pathsep}{os.environ['PATH']}")
        command = f'set -euo pipefail; source "$1"; echo "flags=${{{LINKER_VARIABLE}-unset}}"'
        result = subprocess.run(["bash", "-c", command, "guest", str(LINKER_SNIPPET)],
                                capture_output=True, text=True, env=env, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = result.stdout.splitlines()
        self.assertTrue(lines[-1].startswith("flags="), result.stdout)
        return lines[-1].removeprefix("flags="), "\n".join(lines[:-1])

    def test_every_lane_sources_the_snippet_from_the_checkout_before_it_builds(self):
        for name in LANES:
            with self.subTest(name):
                # The prepare heredoc: from entering the checkout to the build.
                guest = (HERE / name).read_text().split("<<'GUEST'", 1)[1]
                enter = guest.index('cd "$1"\n')
                build = guest.index("cargo test ")
                self.assertIn("source scripts/release/guest-rust-lld.sh\n", guest[enter:build])
                self.assertNotIn("fuse-ld", guest, "the flags live in the snippet alone")

    def test_arm64_linux_links_with_the_toolchains_rust_lld(self):
        self.toolchain_has_rust_lld()
        flags, output = self.source()
        self.assertEqual(flags, f"-Clink-arg=-B{self.gcc_ld} -Clink-arg=-fuse-ld=lld")
        # The lane's log says which linker the build used.
        self.assertIn(str(self.gcc_ld / "ld.lld"), output)
        self.assertIn("LLD 21.1.0", output)

    def test_a_toolchain_without_rust_lld_keeps_the_default_linker(self):
        flags, output = self.source()
        self.assertEqual(flags, "unset")
        self.assertIn("default linker", output)

    def test_flags_already_in_the_environment_win(self):
        self.toolchain_has_rust_lld()
        self.assertEqual(self.source(**{LINKER_VARIABLE: "-Cmine"})[0], "-Cmine")
        self.assertEqual(self.source(**{LINKER_VARIABLE: ""})[0], "")

    def test_other_hosts_keep_the_default_linker(self):
        self.toolchain_has_rust_lld()
        for system, machine in [("Linux", "x86_64"), ("Darwin", "arm64")]:
            with self.subTest(system=system, machine=machine):
                self.host(system, machine)
                self.assertEqual(self.source()[0], "unset")

    def test_no_rustc_keeps_the_default_linker(self):
        self.script(self.bin / "rustc", "exit 1")
        self.assertEqual(self.source()[0], "unset")


def pinned_toolchain():
    """The compiler version `guest-rust-toolchain.sh` names, the one place that does."""
    versions = re.findall(r"(?m)^\s*local pinned=(\S+)$", TOOLCHAIN_SNIPPET.read_text())
    if len(versions) != 1:
        raise AssertionError(f"expected one `local pinned=` line in {TOOLCHAIN_SNIPPET.name}, found {versions}")
    return versions[0]


class GuestBuildToolchainTests(unittest.TestCase):
    """The guest builds with the compiler release builds pin, and says so (#3201).

    The VM used to install rustup's `stable`, so the gate built the candidate
    with whatever was newest that day, never the release's compiler.
    """

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(os.path.realpath(temp.name))
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.installed = self.root / "installed"
        self.installed.mkdir()
        self.log = self.root / "rustup.log"
        self.log.touch()
        self.pinned = pinned_toolchain()
        # A fake rustup: it logs every call, knows a toolchain by a file named
        # after it, and installs one by making that file.
        self.script(self.bin / "rustup", textwrap.dedent(f"""\
            echo "$*" >> "{self.log}"
            case "$1" in
                run) [ -e "{self.installed}/$2" ] ;;
                toolchain) [ "${{FAKE_INSTALL_FAILS:-}}" != yes ] && touch "{self.installed}/$3" ;;
                *) exit 2 ;;
            esac"""))
        # Fake proxies: like rustup's, they answer for the toolchain
        # RUSTUP_TOOLCHAIN names, or for the default one, a newer stable.
        for name in ("rustc", "cargo"):
            self.script(self.bin / name, textwrap.dedent(f"""\
                toolchain=${{RUSTUP_TOOLCHAIN:-1.100.1}}
                [ -e "{self.installed}/$toolchain" ] || {{ echo "toolchain '$toolchain' is not installed" >&2; exit 1; }}
                case "$1 ${{2:-}}" in
                    "--print sysroot") echo "{self.root}/toolchains/$toolchain" ;;
                    *) echo "{name} $toolchain (fake)" ;;
                esac"""))
        (self.installed / "1.100.1").touch()

    def script(self, path, body):
        path.write_text("#!/bin/sh\n" + body + "\n")
        path.chmod(0o755)

    def install(self, version):
        (self.installed / version).touch()

    def source(self, *snippets, check=True, **environment):
        """Source the snippets the way the lanes do; return (toolchain, output) or the failed run."""
        env = {key: value for key, value in os.environ.items()
               if key not in ("RUSTUP_TOOLCHAIN", LINKER_VARIABLE, "RUSTFLAGS")}
        env.update(environment, PATH=f"{self.bin}{os.pathsep}{os.environ['PATH']}")
        # `env` is a child process: it sees the variable only if it was exported.
        command = ('set -euo pipefail; for snippet in "$@"; do source "$snippet"; done; '
                   'echo "toolchain=$(env | sed -n s/^RUSTUP_TOOLCHAIN=//p)"; '
                   f'echo "flags=${{{LINKER_VARIABLE}-unset}}"')
        result = subprocess.run(["bash", "-c", command, "guest", *map(str, snippets or [TOOLCHAIN_SNIPPET])],
                                capture_output=True, text=True, env=env, timeout=60)
        if not check:
            return result
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = result.stdout.splitlines()
        self.assertTrue(lines[-2].startswith("toolchain="), result.stdout)
        self.flags = lines[-1].removeprefix("flags=")
        return lines[-2].removeprefix("toolchain="), "\n".join(lines[:-2])

    def rustup_calls(self):
        return self.log.read_text().splitlines()

    def test_the_guest_pins_the_compiler_release_builds_pin(self):
        workflow = BUILD_WORKFLOW.read_text()
        release_build = re.search(r"(?ms)^  build-binaries:\n(.*?)(?=^  [a-z][a-z-]*:\n|\Z)", workflow).group(1)
        self.assertEqual(re.findall(r"(?m)^\s+toolchain: (\S+)$", release_build), [self.pinned],
                         "guest-rust-toolchain.sh must name the compiler build.yml's build-binaries job pins")

    def test_a_fresh_vm_installs_the_pinned_compiler_as_its_default(self):
        template = TEMPLATE.read_text()
        self.assertEqual(re.findall(r"--default-toolchain (\S+)", template), [self.pinned])
        self.assertNotRegex(template, r"\bstable\b")

    def test_every_lane_pins_the_compiler_before_the_linker_and_the_build(self):
        for name in LANES:
            with self.subTest(name):
                guest = (HERE / name).read_text().split("<<'GUEST'", 1)[1]
                enter = guest.index('cd "$1"\n')
                toolchain = guest.index("source scripts/release/guest-rust-toolchain.sh\n")
                linker = guest.index("source scripts/release/guest-rust-lld.sh\n")
                build = guest.index("cargo test ")
                self.assertLess(enter, toolchain)
                self.assertLess(toolchain, linker, "the linker lives under the pinned toolchain's sysroot")
                self.assertLess(linker, build)
                # Nothing runs a compiler before the pin, and no lane names a version itself.
                self.assertNotRegex(guest[:toolchain], r"\b(cargo|rustc|rustup) ")
                self.assertNotIn(self.pinned, (HERE / name).read_text())

    def test_an_installed_pinned_compiler_is_used_without_an_install(self):
        self.install(self.pinned)
        toolchain, output = self.source()
        self.assertEqual(toolchain, self.pinned)
        self.assertEqual(self.rustup_calls(), [f"run {self.pinned} rustc --version"])
        self.assertNotIn("installing", output)

    def test_a_missing_pinned_compiler_is_installed(self):
        toolchain, output = self.source()
        self.assertEqual(toolchain, self.pinned)
        self.assertEqual(self.rustup_calls(), [f"run {self.pinned} rustc --version",
                                               f"toolchain install {self.pinned} --profile minimal"])
        self.assertIn(f"compiler: installing Rust {self.pinned}", output)

    def test_the_lanes_log_names_the_compiler_and_cargo(self):
        self.install(self.pinned)
        _, output = self.source()
        self.assertIn(f"compiler: rustc {self.pinned} (fake), cargo {self.pinned} (fake)", output.splitlines())

    def test_a_toolchain_already_in_the_environment_wins(self):
        toolchain, output = self.source(RUSTUP_TOOLCHAIN="1.100.1")
        self.assertEqual(toolchain, "1.100.1")
        self.assertEqual(self.rustup_calls(), [])
        self.assertIn("RUSTUP_TOOLCHAIN is already set to '1.100.1'; left alone", output)
        # The log still says what the build gets.
        self.assertIn("compiler: rustc 1.100.1 (fake), cargo 1.100.1 (fake)", output.splitlines())

    def test_a_failed_install_stops_the_lane(self):
        result = self.source(check=False, FAKE_INSTALL_FAILS="yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("toolchain=", result.stdout)

    def test_the_linker_comes_from_the_pinned_toolchain_not_the_default_one(self):
        self.install(self.pinned)
        self.script(self.bin / "uname", 'case "$1" in -m) echo aarch64;; *) echo Linux;; esac')
        for version in (self.pinned, "1.100.1"):
            gcc_ld = self.root / "toolchains" / version / "lib/rustlib/aarch64-unknown-linux-gnu/bin/gcc-ld"
            gcc_ld.mkdir(parents=True)
            self.script(gcc_ld / "ld.lld", f'echo "LLD of {version}"')
        _, output = self.source(TOOLCHAIN_SNIPPET, LINKER_SNIPPET)
        pinned_gcc_ld = self.root / "toolchains" / self.pinned / "lib/rustlib/aarch64-unknown-linux-gnu/bin/gcc-ld"
        self.assertEqual(self.flags, f"-Clink-arg=-B{pinned_gcc_ld} -Clink-arg=-fuse-ld=lld")
        self.assertIn(f"LLD of {self.pinned}", output)


if __name__ == "__main__":
    unittest.main()
