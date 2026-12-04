"""os-stage gives a version whose tries ran out fresh tries (#2602).

`image/mkosi.extra/usr/lib/reliaburger/os-stage` stages an update by hand,
as bun does: it fetches and checks a signed release, then lets
systemd-sysupdate put it in the spare slot and on the ESP. After a failed
update the version's ESP entry reads `+0-2`: no tries left. sysupdate
counts that version installed and writes no fresh entry, and systemd-boot
skips the spent one, so the version could never be staged again. os-stage
removes the version's spent entries first, so sysupdate repairs it with a
fresh `+2-0` entry, and refuses to say "reboot" unless the ESP then has an
entry of the version with tries left.

The test signs a release with a throwaway Ed25519 key and serves it from a
`file://` URL, so it runs the real curl, openssl and sha256sum. A stub
sysupdate behaves as the real one does with the ESP: a version with any
entry there is installed, and gets none; otherwise it writes `+2-0`.
`OS_STAGE_STAGING`, `OS_STAGE_ESP` and `OS_STAGE_SYSUPDATE` point the script
at them.

    python3 -m unittest discover -s image/tests -p 'test_os_stage.py'
"""

import hashlib
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OS_STAGE = ROOT / "image" / "mkosi.extra" / "usr" / "lib" / "reliaburger" / "os-stage"
VERSION = "2026.49.389"

# Like systemd-sysupdate: any entry of the version on the ESP, spent or
# not, makes it installed ("already installed. Skipping update").
INSTALLS = """#!/bin/bash
version=${@: -1}
echo "sysupdate $*" >>"$SYSUPDATE_LOG"
for entry in "$OS_STAGE_ESP"/reliaburger-os_"$version".efi "$OS_STAGE_ESP"/reliaburger-os_"$version"+*.efi; do
    [ -e "$entry" ] && { echo "Selected update '$version' is already installed. Skipping update."; exit 0; }
done
touch "$OS_STAGE_ESP/reliaburger-os_$version+2-0.efi"
"""

# A sysupdate that leaves only a spent entry behind.
WRITES_SPENT = """#!/bin/bash
version=${@: -1}
touch "$OS_STAGE_ESP/reliaburger-os_$version+0-2.efi"
"""

# A sysupdate that writes nothing.
WRITES_NOTHING = "#!/bin/bash\nexit 0\n"


def missing_tools():
    return [tool for tool in ("curl", "openssl", "sha256sum") if shutil.which(tool) is None]


@unittest.skipIf(missing_tools(), f"os-stage needs {', '.join(missing_tools())}")
class OsStage(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name)
        self.release = root / "release"
        self.esp = root / "esp" / "EFI" / "Linux"
        self.staging = root / "staging"
        self.log = root / "sysupdate.log"
        self.sysupdate = root / "sysupdate"
        self.release.mkdir()
        self.esp.mkdir(parents=True)
        key = root / "key.pem"
        self.public = root / "key.pub.pem"
        subprocess.run(["openssl", "genpkey", "-algorithm", "ed25519", "-out", key], check=True)
        subprocess.run(["openssl", "pkey", "-in", key, "-pubout", "-out", self.public], check=True)
        files = {
            f"reliaburger-os_{VERSION}.efi": b"uki",
            f"reliaburger-os_{VERSION}.usr.0a1b-2c.raw.zst": b"usr",
            f"reliaburger-os_{VERSION}.usr-verity.3d4e.raw.zst": b"verity",
        }
        lines = []
        for name, data in files.items():
            (self.release / name).write_bytes(data)
            lines.append(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
        sums = self.release / f"reliaburger-os_{VERSION}.SHA256SUMS"
        sums.write_text("".join(lines))
        subprocess.run(
            ["openssl", "pkeyutl", "-sign", "-inkey", key, "-rawin", "-in", sums,
             "-out", f"{sums}.sig"],
            check=True,
        )

    def tearDown(self):
        self.tmp.cleanup()

    def stage(self, sysupdate=INSTALLS):
        self.sysupdate.write_text(sysupdate)
        self.sysupdate.chmod(0o755)
        env = dict(
            os.environ,
            OS_STAGE_STAGING=str(self.staging),
            OS_STAGE_ESP=str(self.esp),
            OS_STAGE_SYSUPDATE=str(self.sysupdate),
            SYSUPDATE_LOG=str(self.log),
        )
        return subprocess.run(
            ["bash", str(OS_STAGE), self.release.as_uri(), VERSION, str(self.public)],
            env=env, capture_output=True, text=True,
        )

    def on_esp(self):
        return sorted(path.name for path in self.esp.iterdir())

    def test_a_new_version_gets_an_entry_with_two_tries(self):
        (self.esp / "reliaburger-os_2026.49.388.efi").touch()
        done = self.stage()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(
            self.on_esp(),
            ["reliaburger-os_2026.49.388.efi", f"reliaburger-os_{VERSION}+2-0.efi"],
        )
        self.assertIn("reboot to try", done.stdout)

    def test_a_version_whose_tries_ran_out_is_staged_again_with_fresh_tries(self):
        for name in [
            "reliaburger-os_2026.49.388.efi",
            f"reliaburger-os_{VERSION}+0-2.efi",
            f"reliaburger-os_{VERSION}+0.efi",
            # Another version's spent entry, and one whose version only
            # starts with the target's, stay.
            "reliaburger-os_2026.49.387+0-2.efi",
            f"reliaburger-os_{VERSION}1+0-2.efi",
        ]:
            (self.esp / name).touch()
        done = self.stage()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(
            self.on_esp(),
            sorted([
                "reliaburger-os_2026.49.387+0-2.efi",
                "reliaburger-os_2026.49.388.efi",
                f"reliaburger-os_{VERSION}+2-0.efi",
                f"reliaburger-os_{VERSION}1+0-2.efi",
            ]),
        )
        self.assertIn(f"removing reliaburger-os_{VERSION}+0-2.efi: it has no tries left", done.stdout)

    def test_an_entry_with_tries_left_is_kept(self):
        (self.esp / f"reliaburger-os_{VERSION}+1-1.efi").touch()
        done = self.stage()
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
        self.assertEqual(self.on_esp(), [f"reliaburger-os_{VERSION}+1-1.efi"])

    def test_no_reboot_when_the_version_is_left_with_no_tries(self):
        done = self.stage(WRITES_SPENT)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("has no tries left, so systemd-boot wouldn't boot it", done.stdout)
        self.assertNotIn("reboot to try", done.stdout)

    def test_no_reboot_when_sysupdate_wrote_no_entry(self):
        done = self.stage(WRITES_NOTHING)
        self.assertNotEqual(done.returncode, 0)
        self.assertIn(f"left no entry for {VERSION}", done.stdout)


if __name__ == "__main__":
    unittest.main()
