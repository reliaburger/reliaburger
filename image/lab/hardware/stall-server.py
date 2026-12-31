#!/usr/bin/env python3
"""The hardware lab's file server, which can stall mid-file (#2625).

Serves a directory as http.server's file handler does. While the file STALL_FLAG
exists, a GET for an OS update payload (`*.usr.*.raw.zst`) sends the full
Content-Length header and the first STALL_AFTER bytes, then holds the
connection open sending nothing for STALL_SECS. That is the case #2418's
check is for: a download that stops delivering bytes without closing.

Remove the flag file and the same server serves every file whole again, so
the rollout can carry on without restarting anything.

run-lab.sh starts it on the lab router's address from lab.toml.

Usage: stall-server.py DIR --bind ADDRESS [--port 8000]
       [--stall-after 10485760] [--stall-secs 600] [--flag DIR/../stall.on]
"""

import argparse
import functools
import http.server
import os
import re
import socketserver
import sys
import time

PAYLOAD = re.compile(r"\.usr\.[0-9a-f]+\.raw\.zst$")


class Handler(http.server.SimpleHTTPRequestHandler):
    stall_after = 10 * 1024 * 1024
    stall_secs = 600
    flag = ""

    def log_message(self, fmt, *args):
        sys.stderr.write("%s %s %s\n" % (time.strftime("%H:%M:%S", time.gmtime()),
                                         self.address_string(), fmt % args))

    def do_GET(self):
        path = self.translate_path(self.path)
        if not (os.path.exists(self.flag) and PAYLOAD.search(path) and os.path.isfile(path)):
            return super().do_GET()
        size = os.path.getsize(path)
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(size))
        self.end_headers()
        sent = 0
        with open(path, "rb") as f:
            while sent < min(self.stall_after, size):
                chunk = f.read(min(65536, self.stall_after - sent))
                if not chunk:
                    break
                self.wfile.write(chunk)
                sent += len(chunk)
        self.wfile.flush()
        self.log_message("STALL %s after %d of %d bytes, holding %d s", self.path, sent, size, self.stall_secs)
        end = time.monotonic() + self.stall_secs
        try:
            while time.monotonic() < end and os.path.exists(self.flag):
                time.sleep(1)
        finally:
            self.log_message("STALL %s released", self.path)
            self.close_connection = True


class Server(http.server.ThreadingHTTPServer):
    """`ThreadingHTTPServer` without the reverse lookup of its own address.

    HTTPServer's own server_bind asks socket.getfqdn for that name before it
    listens, and one Python on the Studio took 35 s over the lookup (#3051).
    run-lab.sh starts this file with `python3 -I`, so it can't import
    scripts/release/no_lookup_http.py, and binds as that module does."""

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = host
        self.server_port = port


def make_server(directory, bind, port):
    """A server for DIRECTORY on BIND:PORT, bound and listening."""
    return Server((bind, port), functools.partial(Handler, directory=directory))


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("dir")
    p.add_argument("--bind", required=True)
    p.add_argument("--port", type=int, default=8000)
    p.add_argument("--stall-after", type=int, default=10 * 1024 * 1024)
    p.add_argument("--stall-secs", type=int, default=600)
    p.add_argument("--flag", help="stall only while this file exists (default DIR/../stall.on)")
    a = p.parse_args()
    d = os.path.abspath(a.dir)
    Handler.stall_after, Handler.stall_secs = a.stall_after, a.stall_secs
    Handler.flag = a.flag or os.path.join(os.path.dirname(d), "stall.on")
    srv = make_server(d, a.bind, a.port)
    print(f"serving {d} on {a.bind}:{a.port}; stalls after {a.stall_after} bytes while {Handler.flag} exists", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
