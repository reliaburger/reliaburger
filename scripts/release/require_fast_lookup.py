"""Stop with a clear message when python3 is slow to look up loopback's name (#3051).

`http.server`'s servers ask `socket.getfqdn` for the name of the address
they bind before they listen. After a macOS upgrade, Homebrew's Python 3.13
on one Mac took 35 seconds over every reverse lookup of 127.0.0.1 and ::1,
so a server started by a test or a gate listened 35 seconds late and the
step failed far from the cause. The repository's own servers no longer look
up (scripts/release/no_lookup_http.py), but other tools still do, so the
qualification scripts check the host first. Runs on any python3.
"""
import socket
import sys
import threading
import time

LIMIT_SECONDS = 1.0
ADDRESSES = ("127.0.0.1", "::1")


def lookups_are_prompt(lookup=socket.getfqdn, limit=LIMIT_SECONDS):
    """Whether `lookup` answers for both loopback addresses within `limit`
    seconds. An error is an answer; only a lookup still running is slow."""
    deadline = time.monotonic() + limit
    threads = []
    for address in ADDRESSES:
        thread = threading.Thread(target=answer, args=(lookup, address), daemon=True)
        thread.start()
        threads.append(thread)
    for thread in threads:
        thread.join(max(0.0, deadline - time.monotonic()))
    return not any(thread.is_alive() for thread in threads)


def answer(lookup, address):
    try:
        lookup(address)
    except OSError:
        pass


def main():
    if lookups_are_prompt():
        return
    print(
        f"python3 here ({sys.executable}, {sys.version.split()[0]}) took over "
        f"{LIMIT_SECONDS:.0f} s to look up the name of 127.0.0.1 or ::1 "
        "(socket.getfqdn), so any Python HTTP server that looks its address "
        "up listens that much later (#3051). Time it with "
        "`python3 -c 'import socket; socket.getfqdn(\"127.0.0.1\")'`, then fix "
        "the host's resolver or put another python3 first on PATH",
        file=sys.stderr,
    )
    sys.exit(1)


if __name__ == "__main__":
    main()
