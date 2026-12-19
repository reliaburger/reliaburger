"""Tests for failover_gaps.py, the QEMU failover lane's judge (#2109)."""

import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
# Its servers bind without a reverse lookup of their address (#3051).
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "scripts", "release"))

import failover_gaps  # noqa: E402
import no_lookup_http  # noqa: E402


class LongestGap(unittest.TestCase):
    def test_the_gap_runs_from_the_fault_to_the_first_answer_after_it(self):
        samples = failover_gaps.parse_log(
            "1000 ok 404\n"
            "2000 ok 404\n"  # the fault is at 2500
            "3000 fail timed out\n"
            "9000 fail refused\n"
            "11500 ok 404\n"
            "11700 ok 404\n"
        )
        self.assertEqual(failover_gaps.longest_gap(samples, 2500), 9.0)

    def test_a_later_longer_gap_counts_too(self):
        samples = failover_gaps.parse_log("3000 ok 200\n4000 fail x\n9000 ok 200\n")
        self.assertEqual(failover_gaps.longest_gap(samples, 2500), 6.0)

    def test_no_answer_after_the_fault_is_no_gap_at_all(self):
        samples = failover_gaps.parse_log("1000 ok 404\n3000 fail refused\n")
        self.assertIsNone(failover_gaps.longest_gap(samples, 2500))

    def test_lines_it_cannot_read_are_skipped(self):
        samples = failover_gaps.parse_log("garbage\n\n4000 ok 404\n")
        self.assertEqual(samples, [(4000, True)])

    def test_the_command_fails_over_budget_and_passes_within_it(self):
        with tempfile.TemporaryDirectory() as directory:
            log = os.path.join(directory, "probe.log")
            with open(log, "w", encoding="utf-8") as out:
                out.write("1000 ok 404\n12000 ok 404\n")
            self.assertEqual(failover_gaps.main(["gap", log, "1000", "15"]), 0)
            self.assertEqual(failover_gaps.main(["gap", log, "1000", "10"]), 1)
            self.assertEqual(failover_gaps.main(["gap", log, "13000", "15"]), 1)


class Probe(unittest.TestCase):
    """The prober keeps one connection alive, as a browser does, so the
    lane sees what a handover does to a kept-alive client (#2109 review)."""

    def serve(self, close_every):
        import http.server
        import threading

        connections = []

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            served = 0

            def setup(self):
                super().setup()
                connections.append(self.client_address)

            def do_GET(self):
                Handler.served += 1
                close = close_every and Handler.served % close_every == 0
                self.send_response(404)
                self.send_header("content-length", "0")
                if close:
                    self.send_header("connection", "close")
                self.end_headers()
                if close:
                    self.close_connection = True

            def log_message(self, *args):
                pass

        server = no_lookup_http.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        self.addCleanup(server.server_close)
        return f"http://127.0.0.1:{server.server_address[1]}/", connections

    def probe_log(self, url, tries):
        with tempfile.TemporaryDirectory() as directory:
            log = os.path.join(directory, "probe.log")
            failover_gaps.probe(url, log, 0.01, tries=tries)
            with open(log, encoding="utf-8") as lines:
                return lines.read().splitlines()

    def test_every_try_reuses_one_kept_alive_connection(self):
        url, connections = self.serve(close_every=0)
        lines = self.probe_log(url, 6)
        self.assertEqual(len(lines), 6)
        self.assertTrue(all(" ok 404" in line for line in lines), lines)
        self.assertEqual(len(connections), 1, connections)

    def test_a_closed_connection_is_opened_again_and_still_answers(self):
        url, connections = self.serve(close_every=2)
        lines = self.probe_log(url, 6)
        self.assertTrue(all(" ok 404" in line for line in lines), lines)
        self.assertEqual(len(connections), 3, connections)


class HolderOf(unittest.TestCase):
    LISTING = {
        "addresses": [
            {"name": "front", "holder": "trio-2", "generation": 3},
            {"name": "back", "holder": None, "generation": 1},
        ],
        "from_leader": True,
    }

    def test_the_holder_is_read_bare_or_from_the_envelope(self):
        self.assertEqual(failover_gaps.holder_of(self.LISTING, "front"), "trio-2")
        wrapped = {"ok": True, "data": self.LISTING}
        self.assertEqual(failover_gaps.holder_of(wrapped, "front"), "trio-2")

    def test_an_unheld_or_unknown_address_has_no_holder(self):
        self.assertIsNone(failover_gaps.holder_of(self.LISTING, "back"))
        self.assertIsNone(failover_gaps.holder_of(self.LISTING, "nope"))
        self.assertIsNone(failover_gaps.holder_of([], "front"))

    def test_the_command_prints_the_holder_or_fails(self):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "listing.json")
            with open(path, "w", encoding="utf-8") as out:
                json.dump(self.LISTING, out)
            self.assertEqual(failover_gaps.main(["holder", path, "front"]), 0)
            self.assertEqual(failover_gaps.main(["holder", path, "back"]), 1)


if __name__ == "__main__":
    unittest.main()
