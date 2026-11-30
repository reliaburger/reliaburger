"""filter_names.py fails when a nextest filter names a deleted test (#2589)."""
import tempfile
import unittest
from pathlib import Path

import filter_names

MAKEFILE = """test-rootless-runc:
\t$(NEXTEST) --run-ignored=only -E 'binary(owned_rootless) | test(rootless_port_survives) | test(normal_rootless_bun)'
test-gpu:
\t$(NEXTEST) --lib -E 'test(=bun::gpu::tests::detector_finds_hardware) | test(/^grill::apple::/)'
fuzz-corpus-seed:
\t$(NEXTEST) --lib -E 'test(=fuzz::tests::seeds_are_checked_in)'
"""

WORKFLOW = """jobs:
  loop:
    strategy:
      matrix:
        include:
          - name: export
            filter: binary(suite) & test(=log_export::export_reloads_the_checkpoint)
"""


class StaleNames(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        self.write("Makefile", MAKEFILE)
        self.write(".github/workflows/v02-loops.yml", WORKFLOW)
        self.write("tests/owned_rootless.rs",
                   "#[test]\nfn rootless_port_survives_helper_replacement() {}\n")
        self.write("tests/oci_crash.rs",
                   "async fn normal_rootless_bun_recovers() {}\n")
        self.write("src/bun/gpu.rs",
                   "mod tests {\n    fn detector_finds_hardware() {}\n}\n")
        self.write("src/fuzz/tests.rs", "fn seeds_are_checked_in() {}\n")
        self.write("tests/suite/log_export.rs", "async fn export_reloads_the_checkpoint() {}\n")

    def tearDown(self):
        self.tmp.cleanup()

    def write(self, name, text):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def test_every_name_in_the_filters_is_found(self):
        self.assertEqual(filter_names.stale_names(self.root), [])
        self.assertEqual(filter_names.main(["filter_names.py", str(self.root)]), 0)

    def test_a_deleted_substring_test_is_reported_with_its_line(self):
        self.write("tests/owned_rootless.rs", "fn something_else() {}\n")
        self.assertEqual(filter_names.stale_names(self.root),
                         [("Makefile:2", "test(rootless_port_survives)")])
        self.assertEqual(filter_names.main(["filter_names.py", str(self.root)]), 1)

    def test_an_exact_name_must_sit_in_its_module(self):
        # The function still exists, but under another module.
        self.write("src/bun/gpu.rs", "fn unrelated() {}\n")
        self.write("src/grill/gpu.rs", "fn detector_finds_hardware() {}\n")
        self.assertEqual(filter_names.stale_names(self.root),
                         [("Makefile:4", "test(=bun::gpu::tests::detector_finds_hardware)")])

    def test_a_workflow_filter_is_checked_too(self):
        self.write("tests/suite/log_export.rs", "fn other() {}\n")
        self.assertEqual(filter_names.stale_names(self.root),
                         [(".github/workflows/v02-loops.yml:7",
                           "test(=log_export::export_reloads_the_checkpoint)")])

    def test_regex_predicates_are_skipped(self):
        self.assertEqual(list(filter_names.named_tests("test(/^nothing::/) | test(~a) | test(=b)")),
                         [(False, "a"), (True, "b")])


if __name__ == "__main__":
    unittest.main()
