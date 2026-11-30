"""Press the console dashboard's keys on a VM's keyboard and read tty1 (#2150).

    console_tabs.py <monitor socket> [--expect N=TEXT ...] -- <screen command...>

The appliance tests read the console's screen as `/dev/vcs1`, the text the
kernel holds for tty1, and until now only its first tab. This presses each
tab's number key through QEMU's monitor (`sendkey`, which types on the VM's
own keyboard, as a person at the machine would), then the right arrow, and
after each press runs the screen command until the tab bar marks that tab
(`[4 Cluster]`) and the screen holds any `--expect` text for it. So it shows
that tty1's keyboard reaches the console, which reads it in kiosk mode, and
that every tab draws. The screen command prints tty1's text: `ssh ... cat
/dev/vcs1`. It ends back on tab 1, the screen the machine normally shows.

Exits 0 when every tab came up, 1 otherwise, printing the last screen.
"""

import argparse
import socket
import subprocess
import sys
import time

# The tabs the tab bar shows, by number key (src/appliance/console/state.rs).
TABS = {1: "Status", 2: "Metrics", 3: "Workloads", 4: "Cluster", 5: "Versions", 6: "Logs"}

# (key QEMU sends, the tab it should bring up), in order. The arrow checks
# the tabs step as well as jump; the last press leaves the screen on tab 1.
PRESSES = [("2", 2), ("3", 3), ("4", 4), ("5", 5), ("6", 6), ("1", 1), ("right", 2), ("1", 1)]


def marker(tab):
    """What the tab bar shows for the selected tab."""
    return f"[{tab} {TABS[tab]}]"


def shows(screen, tab, expect):
    """Whether `screen` is tab `tab` with every text `expect` names for it."""
    return marker(tab) in screen and all(text in screen for text in expect.get(tab, []))


def parse_expect(values):
    """`N=TEXT` arguments as {N: [TEXT, ...]}."""
    expect = {}
    for value in values:
        number, sep, text = value.partition("=")
        if not sep or not number.isdigit() or int(number) not in TABS or not text:
            raise ValueError(f"--expect wants N=TEXT with N a tab from 1 to 6, not {value!r}")
        expect.setdefault(int(number), []).append(text)
    return expect


# The HMP monitor's prompt. QEMU prints it after its banner when a client
# connects, and again once it has run each command.
PROMPT = b"(qemu) "


def read_to_prompt(connection):
    """Everything the monitor sends up to and including its next prompt."""
    data = b""
    while not data.endswith(PROMPT):
        chunk = connection.recv(4096)
        if not chunk:
            raise ConnectionError(f"QEMU's monitor closed before its prompt, after {data!r}")
        data += chunk
    return data


def sendkey(monitor, key, timeout_s=5):
    """Type `key` on the VM's keyboard through its QEMU monitor socket.
    Returns what QEMU printed for the command, empty when it took it.

    QEMU greets a new client with a banner and a prompt before it reads
    anything, so the banner says nothing about the command. The command's
    own answer is QEMU's echo of it, a line break, any error, then the
    prompt again, and only that prompt means the key was typed."""
    with socket.socket(socket.AF_UNIX) as connection:
        connection.settimeout(timeout_s)
        connection.connect(monitor)
        read_to_prompt(connection)
        connection.sendall(f"sendkey {key}\n".encode())
        answer = read_to_prompt(connection)[: -len(PROMPT)]
    _echo, _, output = answer.partition(b"\r\n")
    return output.decode(errors="replace").strip()


def read_screen(command):
    """tty1's text, as the screen command prints it. vcs1 holds the console
    font's code points (code page 437 for the box drawing), so it decodes
    as Latin-1, which keeps every ASCII byte as it is."""
    result = subprocess.run(command, capture_output=True, timeout=30, check=False)
    return result.stdout.decode("latin-1")


def wait_for(tab, expect, command, deadline_s, read=read_screen, clock=time.monotonic, nap=time.sleep):
    """Read the screen until it shows `tab`, or `deadline_s` passes. Returns
    (whether it did, the last screen read)."""
    deadline = clock() + deadline_s
    screen = ""
    while True:
        try:
            screen = read(command)
        except subprocess.TimeoutExpired:
            screen = ""
        if shows(screen, tab, expect):
            return True, screen
        if clock() >= deadline:
            return False, screen
        nap(1)


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("monitor")
    parser.add_argument("--expect", action="append", default=[])
    parser.add_argument("--wait", type=float, default=20, help="seconds per tab")
    # The screen command is everything after `--`, split off by hand:
    # argparse's REMAINDER would also swallow the options before it.
    if "--" not in argv:
        parser.error("no screen command after --")
    split = argv.index("--")
    args = parser.parse_args(argv[:split])
    command = argv[split + 1:]
    if not command:
        parser.error("no screen command after --")
    try:
        expect = parse_expect(args.expect)
    except ValueError as error:
        parser.error(str(error))
    for key, tab in PRESSES:
        refused = sendkey(args.monitor, key)
        if refused:
            print(f"console_tabs: QEMU refused sendkey {key}: {refused}")
            return 1
        ok, screen = wait_for(tab, expect, command, args.wait)
        if not ok:
            wanted = [marker(tab)] + expect.get(tab, [])
            print(f"console_tabs: key {key} didn't bring up {' and '.join(wanted)}; tty1 shows:")
            print(screen)
            return 1
        print(f"console_tabs: key {key} shows {marker(tab)}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
