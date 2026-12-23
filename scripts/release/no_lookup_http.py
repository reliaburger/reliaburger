#!/usr/bin/env python3
"""HTTP servers that bind without a reverse DNS lookup (#3051).

`http.server.HTTPServer.server_bind` asks `socket.getfqdn` for the name of
the address it has just bound, before it calls `listen`. That lookup is
usually instant, but on one Mac Homebrew's Python 3.13 took 35 seconds over
it for 127.0.0.1, so every server listened 35 seconds late and whatever
waited on it timed out. The classes here bind exactly as the standard
library's do and use the address itself as the server's name.

As a module:

    import no_lookup_http
    no_lookup_http.ThreadingHTTPServer(("127.0.0.1", 0), Handler)

As a drop-in for `python3 -m http.server`, with the same arguments:

    python3 scripts/release/no_lookup_http.py [PORT] [--bind ADDRESS] [--directory DIR]

Standard library only, and any python3: shell scripts and CI runners start
it before anything else is installed.
"""
import argparse
import contextlib
import functools
import http.server
import os
import socket
import socketserver
import sys


class NoLookupBind:
    """Bind like `socketserver.TCPServer`, then name the server after its
    address instead of looking that address's name up."""

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        host, port = self.server_address[:2]
        self.server_name = host
        self.server_port = port


class HTTPServer(NoLookupBind, http.server.HTTPServer):
    """`http.server.HTTPServer` without the reverse lookup."""


class ThreadingHTTPServer(NoLookupBind, http.server.ThreadingHTTPServer):
    """`http.server.ThreadingHTTPServer` without the reverse lookup."""


class DualStackServer(ThreadingHTTPServer):
    """What `python3 -m http.server` runs: an IPv6 socket also takes IPv4."""

    def server_bind(self):
        # An IPv4 socket has no such option.
        with contextlib.suppress(Exception):
            self.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 0)
        super().server_bind()


def make_server(port, bind, directory):
    """A server for `directory` on `bind` (every address when None) and
    `port`, bound and listening, as `python3 -m http.server` makes it."""
    # The family of the first address getaddrinfo gives, as http.server picks it.
    family, _, _, _, address = socket.getaddrinfo(
        bind, port, type=socket.SOCK_STREAM, flags=socket.AI_PASSIVE)[0]

    class Server(DualStackServer):
        address_family = family

    handler = functools.partial(http.server.SimpleHTTPRequestHandler, directory=directory)
    return Server(address[:2], handler)


def main(argv=None):
    parser = argparse.ArgumentParser(description="Serve a directory over HTTP, as `python3 -m http.server` does.")
    parser.add_argument("port", nargs="?", type=int, default=8000)
    parser.add_argument("-b", "--bind", metavar="ADDRESS")
    parser.add_argument("-d", "--directory", default=os.getcwd())
    args = parser.parse_args(argv)
    server = make_server(args.port, args.bind, args.directory)
    host, port = server.socket.getsockname()[:2]
    url_host = f"[{host}]" if ":" in host else host
    print(f"Serving HTTP on {host} port {port} (http://{url_host}:{port}/) ...", flush=True)
    with server:
        try:
            server.serve_forever()
        except KeyboardInterrupt:
            print("\nKeyboard interrupt received, exiting.")
            sys.exit(0)


if __name__ == "__main__":
    main()
