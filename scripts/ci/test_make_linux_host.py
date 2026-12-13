"""`make test-linux` on the host it runs on (#2928).

On arm64 Linux the lib test binary's code is larger than the 128 MiB a
direct branch reaches, and GNU ld fails to link it ("relocation truncated to
fit: R_AARCH64_CALL26"). The Linux test targets link with rustup's rust-lld
there, when the toolchain has it, and leave every other host alone. And
`make test-linux` refuses to start as a plain user, whose cgroup tests fail
only after the whole build.

Each case runs the real Makefile with fake `uname`, `id` and `rustc` first
on PATH, and a fake cargo that prints the linker flags Make handed it.
"""
from pathlib import Path
import os
import stat
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
VARIABLE = "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"


class LinuxHost(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.directory = Path(temp.name)
        self.bin = self.directory / "bin"
        self.bin.mkdir()
        self.sysroot = self.directory / "sysroot"
        self.gcc_ld = self.sysroot / "lib/rustlib/aarch64-unknown-linux-gnu/bin/gcc-ld"
        self.gcc_ld.mkdir(parents=True)
        self.script("rustc", f'[ "$1 $2" = "--print sysroot" ] && echo "{self.sysroot}"')
        # The fake cargo stops Make at the recipe's first build.
        self.script("cargo", f'echo "{VARIABLE}=${{{VARIABLE}-unset}}"; exit 3')

    def script(self, name, body):
        path = self.bin / name
        path.write_text("#!/bin/sh\n" + body + "\n")
        path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def host(self, system, machine, user_id):
        self.script("uname", f'case "$1" in -s) echo {system};; -m) echo {machine};; *) echo {system};; esac')
        self.script("id", f'case "$1" in -u) echo {user_id};; *) echo tester;; esac')

    def make(self, target="test-linux", *arguments, environment=None):
        env = {key: value for key, value in os.environ.items()
               if key not in (VARIABLE, "RUSTFLAGS", "LINUX_AS_USER", "MAKEFLAGS")}
        env.update(environment or {})
        env["PATH"] = f"{self.bin}:{env['PATH']}"
        return subprocess.run(["make", "--no-print-directory", "-C", str(ROOT), target, "CARGO=cargo",
                               *arguments], capture_output=True, text=True, env=env, timeout=60)

    def flags(self, result):
        self.assertEqual(result.returncode, 2, result.stderr)
        line = next(line for line in result.stdout.splitlines() if line.startswith(VARIABLE + "="))
        return line.split("=", 1)[1]

    def test_arm64_linux_links_the_linux_tests_with_rust_lld(self):
        self.host("Linux", "aarch64", 0)
        (self.gcc_ld / "ld.lld").touch()
        for target in ("test-linux", "test-rootless-runc"):
            self.assertEqual(self.flags(self.make(target)),
                             f"-Clink-arg=-B{self.gcc_ld} -Clink-arg=-fuse-ld=lld", target)

    def test_arm64_linux_without_rust_lld_keeps_the_default_linker(self):
        self.host("Linux", "aarch64", 0)
        self.assertEqual(self.flags(self.make()), "unset")

    def test_x86_64_linux_keeps_the_default_linker(self):
        self.host("Linux", "x86_64", 0)
        (self.gcc_ld / "ld.lld").touch()
        self.assertEqual(self.flags(self.make()), "unset")

    def test_flags_already_in_the_environment_win(self):
        self.host("Linux", "aarch64", 0)
        (self.gcc_ld / "ld.lld").touch()
        self.assertEqual(self.flags(self.make(environment={VARIABLE: "-Cmine"})), "-Cmine")

    def test_other_targets_keep_the_default_linker(self):
        self.host("Linux", "aarch64", 0)
        (self.gcc_ld / "ld.lld").touch()
        self.assertEqual(self.flags(self.make("warm-executables")), "unset")

    def test_a_plain_user_is_refused_before_the_build(self):
        self.host("Linux", "aarch64", 1000)
        result = self.make()
        self.assertEqual(result.returncode, 2)
        self.assertNotIn(VARIABLE, result.stdout)
        self.assertIn("needs root", result.stderr)
        self.assertIn("scripts/ci/as-root systemd-run --scope --quiet -p Delegate=yes make test-linux",
                      result.stderr)

    def test_linux_as_user_runs_it_as_a_plain_user(self):
        self.host("Linux", "aarch64", 1000)
        self.assertEqual(self.flags(self.make("test-linux", "LINUX_AS_USER=1")), "unset")


if __name__ == "__main__":
    unittest.main()
