"""qualify-ssh-setup.sh as a gate lane (0.4.1): given a candidate's
--base-url, it fetches the candidate's relish for this host, checks it and
candidate.json, and has the nodes install from the same mirror."""
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
SCRIPT = HERE / "qualify-ssh-setup.sh"


def run_script(*arguments):
    environment = dict(os.environ, PATH="/usr/bin:/bin")
    return subprocess.run(["bash", str(SCRIPT), *arguments], capture_output=True, text=True,
                          env=environment, timeout=30)


class CandidateTests(unittest.TestCase):
    def test_a_relish_or_a_base_url_but_not_both(self):
        result = run_script("--relish", "/bin/sh", "--base-url", "https://x.test/d",
                            "--record", "/tmp/rb-ssh-lane-not-there.md")
        self.assertEqual(result.returncode, 2)
        self.assertIn("not both", result.stderr)

    def test_the_base_url_must_be_https(self):
        result = run_script("--base-url", "http://x.test/d", "--record", "/tmp/rb-ssh-lane-not-there.md")
        self.assertEqual(result.returncode, 2)
        self.assertIn("HTTPS", result.stderr)

    def test_a_qualified_digest_must_be_sha256(self):
        result = run_script("--base-url", "https://x.test/d", "--qualified-digest", "abc",
                            "--record", "/tmp/rb-ssh-lane-not-there.md")
        self.assertEqual(result.returncode, 2)
        self.assertIn("SHA-256", result.stderr)

    def test_the_nodes_install_from_the_candidates_mirror(self):
        script = SCRIPT.read_text()
        self.assertIn('setup_options+=(--release-mirror "$base_url")', script)
        self.assertIn('process_runtime.py" verify "$work/candidate.json"', script)
        self.assertIn("| Candidate |", script)

    def test_a_record_is_never_overwritten(self):
        with tempfile.NamedTemporaryFile(suffix=".md") as existing:
            result = run_script("--base-url", "https://x.test/d", "--record", existing.name)
        self.assertEqual(result.returncode, 2)
        self.assertIn("never overwritten", result.stderr)


if __name__ == "__main__":
    unittest.main()
