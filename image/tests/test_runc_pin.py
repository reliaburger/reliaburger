"""Tests for the appliance's own runc (#2909): image/tests/runc_pin.py, and
the two mkosi scripts that fetch, check and build the pinned release
(image/mkosi.prepare.chroot, image/mkosi.build.chroot).

    python3 -m unittest discover -s image/tests -p 'test_runc_pin.py'
"""

import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
IMAGE = HERE.parent
CHECK = HERE / "runc_pin.py"
PREPARE = IMAGE / "mkosi.prepare.chroot"
BUILD = IMAGE / "mkosi.build.chroot"


def run(*args, stdin=None):
    return subprocess.run([sys.executable, str(CHECK), *map(str, args)],
                          capture_output=True, text=True, input=stdin)


SHA = "d2a81455be48938b80ba512a9b472826de111aa8a63d50329ff5596ea97dd0a7"


def conf(version="1.4.4", sha=SHA, packages=("systemd", "libseccomp2", "buildah"),
         build_packages=("golang-go", "libseccomp-dev", "gcc", "libc6-dev", "make",
                         "pkgconf", "xz-utils")):
    lines = ["[Content]", "Packages="]
    lines += [f"        {p}" for p in packages]
    lines += ["BuildPackages="]
    lines += [f"        {p}" for p in build_packages]
    lines += ["", "[Build]", "Environment="]
    if version is not None:
        lines.append(f"        RUNC_VERSION={version}")
    if sha is not None:
        lines.append(f"        RUNC_SHA256={sha}")
    return "\n".join(lines) + "\n"


# `runc --version` as the image's build prints it: the tag as its commit,
# the image's Go and the libseccomp it runs against.
BUILT_1_4_4 = ("runc version 1.4.4\ncommit: v1.4.4\nspec: 1.3.0\n"
               "go: go1.26.0\nlibseccomp: 2.6.0\n")


class Scratch(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)

    def tearDown(self):
        self.tmp.cleanup()

    def image(self, text, drop_ins=()):
        image = self.dir / "image"
        (image / "mkosi.conf.d").mkdir(parents=True, exist_ok=True)
        (image / "mkosi.conf").write_text(text)
        for name, body in drop_ins:
            (image / "mkosi.conf.d" / name).write_text(body)
        for script in (PREPARE, BUILD):
            shutil.copy2(script, image / script.name)
        return image


class Config(Scratch):
    def test_the_repository_s_image_pins_its_runc(self):
        done = run("config", IMAGE)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_the_repository_pins_a_runc_that_keeps_fast_exec_exits(self):
        # runc#5208 (1.3.0 to 1.3.5, 1.4.0 to 1.4.1) is why the image builds
        # its own runc; a pin back into that range would undo it.
        version = run("version", IMAGE).stdout.strip()
        major, minor, patch = (int(part) for part in version.split("."))
        self.assertFalse((major, minor) == (1, 3) and patch <= 5, version)
        self.assertFalse((major, minor) == (1, 4) and patch <= 1, version)

    def test_version_prints_the_pin(self):
        done = run("version", self.image(conf(version="1.4.4")))
        self.assertEqual((done.returncode, done.stdout), (0, "1.4.4\n"))

    def test_a_good_pin_passes(self):
        done = run("config", self.image(conf()))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("runc 1.4.4", done.stdout)

    def test_a_missing_or_malformed_pin_fails(self):
        for version, sha, says in [
            (None, SHA, "RUNC_VERSION"),
            ("1.4", SHA, "RUNC_VERSION"),
            ("v1.4.4", SHA, "RUNC_VERSION"),
            ("1.4.4", None, "RUNC_SHA256"),
            ("1.4.4", SHA[:-1], "RUNC_SHA256"),
            ("1.4.4", SHA.upper(), "RUNC_SHA256"),
        ]:
            with self.subTest(version=version, sha=sha):
                done = run("config", self.image(conf(version=version, sha=sha)))
                self.assertEqual(done.returncode, 1)
                self.assertIn(says, done.stdout)

    def test_ubuntu_s_runc_package_fails_wherever_it_is_named(self):
        # Its /usr/sbin/runc comes first on systemd's PATH, ahead of ours.
        lab = "[Match]\nProfiles=lab\n\n[Content]\nPackages=openssh-server runc\n"
        for text, drop_ins in [
            (conf(packages=("systemd", "libseccomp2", "runc")), ()),
            (conf(), [("30-lab.conf", lab)]),
        ]:
            with self.subTest(drop_ins=drop_ins):
                done = run("config", self.image(text, drop_ins))
                self.assertEqual(done.returncode, 1)
                self.assertIn("Ubuntu's runc", done.stdout)

    def test_libseccomp_has_to_be_named(self):
        # Our runc links against it, and apt doesn't know our runc needs it.
        done = run("config", self.image(conf(packages=("systemd", "buildah"))))
        self.assertEqual(done.returncode, 1)
        self.assertIn("libseccomp2", done.stdout)

    def test_each_missing_build_package_fails_naming_it(self):
        full = ("golang-go", "libseccomp-dev", "gcc", "libc6-dev", "make", "pkgconf", "xz-utils")
        for missing in full:
            with self.subTest(missing=missing):
                done = run("config", self.image(
                    conf(build_packages=[p for p in full if p != missing])))
                self.assertEqual(done.returncode, 1)
                self.assertIn(missing, done.stdout)

    def test_the_scripts_have_to_be_there_and_executable(self):
        for script in (PREPARE.name, BUILD.name):
            with self.subTest(script=script):
                image = self.image(conf())
                (image / script).chmod(0o644)
                done = run("config", image)
                self.assertEqual(done.returncode, 1)
                self.assertIn(script, done.stdout)


class Installed(Scratch):
    def test_the_pinned_version_passes(self):
        done = run("installed", self.image(conf()), "-", stdin=BUILT_1_4_4)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_another_version_fails_naming_both(self):
        for output in ("runc version 1.4.0-0ubuntu1\nspec: 1.2.1\n",
                       "runc version 1.4.5\n", "bash: runc: command not found\n", ""):
            with self.subTest(output=output):
                done = run("installed", self.image(conf()), "-", stdin=output)
                self.assertEqual(done.returncode, 1)
                self.assertIn("1.4.4", done.stdout)

    def test_it_reads_a_file_too(self):
        output = self.dir / "runc-version"
        output.write_text(BUILT_1_4_4)
        done = run("installed", self.image(conf()), output)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)


class Manifest(Scratch):
    def manifest(self, *names):
        path = self.dir / "reliaburger-os_1.manifest"
        path.write_text(json.dumps({
            "packages": [{"type": "deb", "name": n, "version": "1"} for n in names]}))
        return path

    def test_a_manifest_without_ubuntu_s_runc_passes(self):
        done = run("manifest", self.manifest("systemd", "libseccomp2", "buildah"))
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_ubuntu_s_runc_fails(self):
        # Nothing depends on it today (Buildah only recommends crun), so it
        # can only come back as someone's new dependency.
        done = run("manifest", self.manifest("systemd", "libseccomp2", "runc"))
        self.assertEqual(done.returncode, 1)
        self.assertIn("Ubuntu's runc", done.stdout)

    def test_a_manifest_without_libseccomp_fails(self):
        done = run("manifest", self.manifest("systemd", "buildah"))
        self.assertEqual(done.returncode, 1)
        self.assertIn("libseccomp2", done.stdout)


class Newer(Scratch):
    TAGS = ("v1.6.0", "v1.6.0-rc.2", "v1.5.3", "v1.4.4", "v1.4.3", "v1.3.7")

    def test_nothing_newer_in_the_pinned_series_passes_and_names_newer_series(self):
        done = run("newer", self.image(conf(version="1.4.4")), *self.TAGS)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("1.5.3", done.stdout)
        self.assertIn("1.6.0", done.stdout)
        self.assertNotIn("rc", done.stdout)

    def test_a_newer_patch_in_the_pinned_series_fails(self):
        done = run("newer", self.image(conf(version="1.4.3")), *self.TAGS)
        self.assertEqual(done.returncode, 1)
        self.assertIn("1.4.4", done.stdout)

    def test_the_newest_series_needs_no_mention(self):
        done = run("newer", self.image(conf(version="1.6.0")), *self.TAGS)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertIn("newest", done.stdout)


def tarball(directory, version):
    """A release tarball the way upstream lays it out: runc-<version>/..."""
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:xz") as tar:
        body = f"{version}\n".encode()
        info = tarfile.TarInfo(f"runc-{version}/VERSION")
        info.size = len(body)
        tar.addfile(info, io.BytesIO(body))
    path = directory / "runc.tar.xz"
    path.write_bytes(data.getvalue())
    return path


@unittest.skipUnless(shutil.which("sha256sum") and shutil.which("xz"),
                     "the prepare script uses sha256sum and tar -J")
class Prepare(Scratch):
    def fake_curl(self, served):
        bin_dir = self.dir / "bin"
        bin_dir.mkdir(exist_ok=True)
        curl = bin_dir / "curl"
        # Copies the tarball to curl's -o and records the URL it was asked for.
        curl.write_text(
            "#!/bin/bash\n"
            "while [ $# -gt 0 ]; do\n"
            '  case $1 in -o) out=$2; shift 2;; -*) shift;; *) url=$1; shift;; esac\n'
            "done\n"
            f'echo "$url" > "{self.dir}/url"\n'
            f'cp "{served}" "$out"\n')
        curl.chmod(0o755)
        return bin_dir

    def prepare(self, sha, *args):
        served = tarball(self.dir, "1.4.4")
        env = dict(os.environ,
                   PATH=f"{self.fake_curl(served)}:{os.environ['PATH']}",
                   RUNC_VERSION="1.4.4", RUNC_SHA256=sha(served),
                   RUNC_SOURCE_DIR=str(self.dir / "src"))
        return subprocess.run([str(PREPARE), *args], env=env, capture_output=True, text=True)

    def test_the_build_run_fetches_the_release_and_unpacks_it_when_it_matches(self):
        done = self.prepare(lambda path: hashlib.sha256(path.read_bytes()).hexdigest(), "build")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual((self.dir / "src" / "VERSION").read_text(), "1.4.4\n")
        self.assertEqual(
            (self.dir / "url").read_text().strip(),
            "https://github.com/opencontainers/runc/releases/download/v1.4.4/runc.tar.xz")

    def test_a_tarball_that_doesn_t_match_the_pin_stops_the_build(self):
        done = self.prepare(lambda path: "0" * 64, "build")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("RUNC_SHA256", done.stderr)
        self.assertFalse((self.dir / "src" / "VERSION").exists())

    def test_the_final_run_does_nothing(self):
        done = self.prepare(lambda path: "0" * 64, "final")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertFalse((self.dir / "url").exists())


class Build(Scratch):
    def build(self, reports):
        src = self.dir / "src"
        src.mkdir()
        bin_dir = self.dir / "bin"
        bin_dir.mkdir()
        # Stands in for runc's Makefile: `make runc` leaves ./runc behind.
        make = bin_dir / "make"
        make.write_text(
            "#!/bin/bash\n"
            f'echo "$@" > "{self.dir}/make-args"\n'
            f"printf '#!/bin/sh\\nprintf \"{reports}\"\\n' > runc\n"
            "chmod +x runc\n")
        make.chmod(0o755)
        env = dict(os.environ, PATH=f"{bin_dir}:{os.environ['PATH']}",
                   RUNC_VERSION="1.4.4", RUNC_SOURCE_DIR=str(src),
                   DESTDIR=str(self.dir / "dest"))
        return subprocess.run([str(BUILD)], env=env, capture_output=True, text=True)

    def test_the_pinned_build_lands_where_ubuntu_s_runc_did(self):
        done = self.build("runc version 1.4.4\\ncommit: v1.4.4\\n")
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        installed = self.dir / "dest" / "usr" / "bin" / "runc"
        self.assertTrue(os.access(installed, os.X_OK))
        # The tarball has no git history, so the tag names the commit.
        self.assertEqual((self.dir / "make-args").read_text().split(), ["runc", "COMMIT=v1.4.4"])

    def test_a_build_that_reports_another_version_installs_nothing(self):
        done = self.build("runc version 1.4.3\\n")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("1.4.4", done.stderr)
        self.assertFalse((self.dir / "dest" / "usr" / "bin" / "runc").exists())


if __name__ == "__main__":
    unittest.main()
