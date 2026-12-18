"""The hardware lab's config and the plugs' Tuya keys are never committed
(#2656). lab.toml names the lab's machines and addresses; plugs.json holds
each plug's local key, which switches it from anywhere on its network.
`python -m tinytuya wizard` writes the keys to four more files wherever it
runs. .gitignore covers all of them, here and in any directory, and these
tests fail if a rule goes, or if one ever hides the committed example.

    python3 -m unittest discover -s image/tests -p 'test_lab_ignore.py'
"""

import shutil
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SECRETS = [
    "image/lab/lab.toml",
    "image/lab/plugs.json",
    "image/lab/hardware/plugs.json",
    "plugs.json",
    "lab.toml",
    "devices.json",
    "image/lab/tinytuya.json",
    "image/lab/hardware/tuya-raw.json",
    "image/lab/snapshot.json",
]
COMMITTED = [
    "image/lab/lab.example.toml",
    "image/lab/run-lab.sh",
    "image/lab/hardware/power.py",
    "image/lab/hardware/labconf.py",
]


def git(*args):
    return subprocess.run(["git", "-C", str(ROOT), *args], capture_output=True, text=True)


@unittest.skipUnless(shutil.which("git") and (ROOT / ".git").exists(), "needs the git checkout")
class LabIgnore(unittest.TestCase):
    def test_the_lab_config_and_plug_keys_are_ignored(self):
        for path in SECRETS:
            with self.subTest(path=path):
                # --no-index checks the rules even for a path that is tracked.
                self.assertEqual(git("check-ignore", "-q", "--no-index", path).returncode, 0,
                                 f"{path} is not ignored")

    def test_the_example_and_the_lane_are_not_ignored(self):
        for path in COMMITTED:
            with self.subTest(path=path):
                self.assertEqual(git("check-ignore", "-q", "--no-index", path).returncode, 1,
                                 f"{path} is ignored")

    def test_no_secret_file_is_tracked(self):
        names = {Path(p).name for p in SECRETS}
        tracked = [p for p in git("ls-files").stdout.splitlines() if Path(p).name in names]
        self.assertEqual(tracked, [])


if __name__ == "__main__":
    unittest.main()
