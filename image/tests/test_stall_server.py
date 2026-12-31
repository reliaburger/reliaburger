"""Tests for image/lab/hardware/stall-server.py, the hardware lab's file server.

    python3 -m unittest discover -s image/tests -p 'test_stall_server.py'
"""

import importlib.util
import os
import socket
import tempfile
import threading
import unittest
import urllib.request
from unittest import mock

PATH = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "lab", "hardware", "stall-server.py")
SPEC = importlib.util.spec_from_file_location("stall_server", PATH)
stall_server = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(stall_server)


class StallServer(unittest.TestCase):
    def test_it_listens_without_looking_up_its_own_address(self):
        # http.server's HTTPServer asks socket.getfqdn for the name of the
        # address it binds before it listens; one Python on the Studio took
        # 35 s over that lookup (#3051). The lab's server must not ask.
        with tempfile.TemporaryDirectory() as directory:
            with open(os.path.join(directory, "hello.txt"), "w") as file:
                file.write("hello")
            with mock.patch.object(socket, "getfqdn", side_effect=AssertionError("getfqdn called")):
                server = stall_server.make_server(directory, "127.0.0.1", 0)
            self.addCleanup(server.server_close)
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(server.shutdown)
            port = server.server_address[1]
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/hello.txt", timeout=5) as answer:
                self.assertEqual(answer.read(), b"hello")
            self.assertEqual(server.server_name, "127.0.0.1")


if __name__ == "__main__":
    unittest.main()
