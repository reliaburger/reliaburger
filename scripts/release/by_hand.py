#!/usr/bin/env python3
"""Turn docs/linux-servers.md into the steps qualify-by-hand.sh types into
three VMs, stdlib only.

The lane follows the guide as a person would: it reads each command and
config file out of the guide's numbered sections rather than keeping its own
copy, so a change to the guide changes what the gate runs, and a change that
moves or drops a block the lane needs fails here, naming the section
(`GuideChanged`). The lane's substitutions are the ones a reader makes:

- the example addresses 192.168.0.101 to .103 become the VMs' own;
- §2.1's `VERSION` and `BASE_URL` name the candidate;
- §3.1's root CA backup goes to /root, sealed with `--passphrase-file`, as
  the guide says to do in a script;
- §3.4's `export` lines start every command run on node 1 after it, as they
  would stay set in the reader's shell;
- §3.5's edit of the unit's `--listen` is made with the text the guide gives;
- the pipes over `ssh user@NODE` in §4.1 and §4.2 run their two ends on the
  two VMs, joined on the host, since the VMs have no SSH keys for each other;
- §4.3's `sha256:<ROOT_CA_FINGERPRINT>` becomes the fingerprint §3.1 printed
  (the lane fills in `FINGERPRINT` once it has it);
- §5 (relish on a laptop) is left out: node 1 is the management host.

    by_hand.py render GUIDE OUT --addresses A,B,C --version V --base-url URL
                      [--extra-toml FILE] [--until SECTION]
    by_hand.py fingerprint INIT_OUTPUT_FILE
    by_hand.py voters STATUS_TEXT_FILE
    by_hand.py ready APPS_JSON_FILE
    by_hand.py installed CANDIDATE_JSON ASSET SHA256

`render` writes one file per step and `steps.tsv`, one line a step:
`id kind node section retry label file [path-or-target]` (nodes from 1).
"""
from dataclasses import dataclass
import json
from pathlib import Path
import re
import sys
import tomllib

EXAMPLE_ADDRESSES = ("192.168.0.101", "192.168.0.102", "192.168.0.103")
NODE_NAMES = ("node-01", "node-02", "node-03")
FINGERPRINT = "__ROOT_CA_FINGERPRINT__"
HEADING = re.compile(r"^#{2,4} (\d+(?:\.\d+)?)\.? ")
FENCE = re.compile(r"^(\s*)```(\w*)\s*$")


class GuideChanged(ValueError):
    """The guide no longer has a block, or a line in it, that the lane types."""


@dataclass
class Block:
    section: str
    language: str
    text: str


@dataclass
class Step:
    kind: str  # run, file, userfile, pipe or edit
    node: int  # 0-based
    section: str
    label: str
    text: str
    path: str = ""
    target: int = -1  # the receiving node of a pipe
    retry: int = 0  # seconds to keep retrying a check a reader would repeat


def blocks(text):
    """Every fenced block in the guide, filed under the numbered section
    above it (an unnumbered heading keeps its parent's number)."""
    found = []
    section = ""
    fence = None
    lines = []
    for line in text.splitlines(keepends=True):
        if fence is None:
            heading = HEADING.match(line)
            if heading:
                section = heading.group(1)
                continue
            opening = FENCE.match(line)
            if opening:
                fence = opening
                lines = []
            continue
        if FENCE.match(line) and not FENCE.match(line).group(2):
            indent = len(fence.group(1))
            found.append(Block(section, fence.group(2), "".join(item[indent:] if item[:indent].isspace() else item
                                                               for item in lines)))
            fence = None
            continue
        lines.append(line)
    return found


def block(found, section, language, containing=None, index=0):
    """The INDEXth block of LANGUAGE in SECTION (with CONTAINING in it)."""
    matches = [b for b in found if b.section == section and b.language == language
               and (containing is None or containing in b.text)]
    if len(matches) <= index:
        what = f" containing {containing!r}" if containing else ""
        raise GuideChanged(f"docs/linux-servers.md §{section} has no {language} block{what} any more")
    return matches[index].text


def substitute_addresses(text, addresses):
    for example, address in zip(EXAMPLE_ADDRESSES, addresses):
        text = text.replace(example, address)
    return text


def set_assignment(script, name, value):
    """Set a `NAME="..."` line in a shell block to VALUE."""
    line = re.compile(rf'(?m)^{re.escape(name)}="[^"\n]*"$')
    if not line.search(script):
        raise GuideChanged(f"§2.1's install block has no {name}=\"...\" line any more")
    return line.sub(f'{name}="{value}"', script, count=1)


def install_script(guide, version, base_url):
    script = block(blocks(guide), "2.1", "sh", "sha256sum --check")
    script = set_assignment(script, "VERSION", version)
    return set_assignment(script, "BASE_URL", base_url)


def joined(text):
    """Shell lines with their backslash continuations joined, comments and
    blank lines dropped."""
    text = re.sub(r"\\\n\s*", " ", text)
    return [line.strip() for line in text.splitlines() if line.strip() and not line.strip().startswith("#")]


def init_command(guide, root_backup, passphrase_file):
    command = block(blocks(guide), "3.1", "sh", "relish init")
    if "/media/usb/prod-root-backup.age" not in command:
        raise GuideChanged("§3.1's relish init no longer writes /media/usb/prod-root-backup.age")
    command = command.replace("/media/usb/prod-root-backup.age", root_backup)
    return command.rstrip("\n") + f" --passphrase-file {passphrase_file}\n"


def node_config(guide, index, addresses, extra=""):
    found = blocks(guide)
    section = ("3.2", "4.3", "4.4")[index]
    config = substitute_addresses(block(found, section, "toml", "[node]"), addresses)
    if extra:
        config = config.rstrip("\n") + "\n\n" + extra.strip("\n") + "\n"
    if tomllib.loads(config)["node"]["name"] != NODE_NAMES[index]:
        raise GuideChanged(f"§{section}'s node.toml no longer names {NODE_NAMES[index]}")
    return config


def unit_file(guide, index):
    return block(blocks(guide), ("3.3", "4.3", "4.4")[index], "ini", "ExecStart=")


def open_listener(guide, unit):
    """§3.5's edit: change `--listen 127.0.0.1:9117` to `--listen 0.0.0.0:9117`."""
    old, new = "--listen 127.0.0.1:9117", "--listen 0.0.0.0:9117"
    if f"change `{old}` to `{new}`" not in guide or old not in unit:
        raise GuideChanged("§3.5 no longer changes the unit's --listen from 127.0.0.1 to 0.0.0.0")
    return unit.replace(old, new)


def join_command(guide, index, addresses):
    command = block(blocks(guide), ("4.3", "4.4")[index - 1], "sh", "relish join")
    if "sha256:<ROOT_CA_FINGERPRINT>" not in command:
        raise GuideChanged("§4.3's relish join no longer pins sha256:<ROOT_CA_FINGERPRINT>")
    return substitute_addresses(command.replace("sha256:<ROOT_CA_FINGERPRINT>", FINGERPRINT), addresses)


PIPE = re.compile(r"^(.*?)\s*\|\s*ssh\s+\S+@(\S+)\s+'(.*)'$")


def pipes(text):
    """(left, address, right) for each `LEFT | ssh user@ADDRESS 'RIGHT'`."""
    found = []
    for line in joined(text):
        match = PIPE.match(line)
        if not match:
            raise GuideChanged(f"expected a pipe over ssh, found {line!r}")
        found.append(match.groups())
    return found


def exports(guide):
    """§3.4's `export` lines, which stay set in the reader's shell."""
    lines = [line for line in block(blocks(guide), "3.4", "sh", "token create").splitlines()
             if line.startswith("export ")]
    if not any("RELIABURGER_TOKEN" in line for line in lines):
        raise GuideChanged("§3.4 no longer exports RELIABURGER_TOKEN")
    # Before the token exists, the export of it would fail under errexit.
    lines = [f'[ ! -f ~/.reliaburger/admin.token ] || {line}' if "RELIABURGER_TOKEN" in line else line
             for line in lines]
    return "\n".join(lines) + "\n"


def mint_block(guide):
    """§3.4's block that mints the admin token, which must first wait for
    Bun's API to answer."""
    text = block(blocks(guide), "3.4", "sh", "token create")
    health = "https://127.0.0.1:9117/v1/health"
    if health not in text or text.index(health) > text.index("relish token create"):
        raise GuideChanged("§3.4 no longer waits for Bun's API before it mints the token")
    return text


def plan(guide, addresses, version, base_url, extra_toml="", until=None):
    """Every step of the guide, in the order a reader takes them."""
    found = blocks(guide)
    environment = exports(guide)
    steps = []

    def run(node, section, label, text, retry=0, managed=False):
        steps.append(Step("run", node, section, label, (environment if managed else "") + text, retry=retry))

    for node in range(3):
        run(node, "1", "install the packages", block(found, "1", "sh", "apt-get install"))
        run(node, "1", "mount the BPF filesystem", block(found, "1", "sh", "mount -t bpf"))
        run(node, "2.1", "install bun and relish", install_script(guide, version, base_url))
        run(node, "2.1", "check the versions", block(found, "2.1", "sh", "bun --version"))
        run(node, "2.2", "make the directories", block(found, "2.2", "sh"))
        run(node, "2.3", "keep Bun's code in memory", block(found, "2.3", "sh"))
    run(0, "3.1", "(harness) a passphrase file for the root CA backup",
        "head -c 32 /dev/urandom | base64 | sudo install -m 0600 /dev/stdin /root/rb-root-passphrase\n")
    run(0, "3.1", "relish init", init_command(guide, "/root/prod-root-backup.age", "/root/rb-root-passphrase"))
    steps.append(Step("file", 0, "3.2", "node 1's node.toml", node_config(guide, 0, addresses, extra_toml),
                      path="/etc/reliaburger/node.toml"))
    steps.append(Step("file", 0, "3.3", "node 1's unit", unit_file(guide, 0),
                      path="/etc/systemd/system/reliaburger.service"))
    run(0, "3.3", "start Bun", block(found, "3.3", "sh", "enable --now"))
    run(0, "3.3", "check Bun", block(found, "3.3", "sh", "systemctl status"), retry=60)
    # The token is minted once: retrying it would mint another. systemctl
    # calls Bun active before its API listens, so the guide's own block
    # waits for the API before the token command.
    run(0, "3.4", "the admin token", mint_block(guide))
    run(0, "3.4", "relish status", block(found, "3.4", "sh", "relish status"), retry=60, managed=True)
    steps.append(Step("edit", 0, "3.5", "open the listener", open_listener(guide, unit_file(guide, 0)),
                      path="/etc/systemd/system/reliaburger.service"))
    run(0, "3.5", "restart Bun", block(found, "3.5", "sh", "systemctl restart"))
    run(0, "3.5", "relish status", block(found, "3.5", "sh", "relish status"), retry=120, managed=True)
    for section, containing, label in (("4.1", "master.key", "copy the master key"),
                                       ("4.2", "join-token create", "a join token")):
        for left, address, right in pipes(block(found, section, "sh", containing)):
            target = EXAMPLE_ADDRESSES.index(address)
            steps.append(Step("pipe", 0, section, f"{label} to node {target + 1}",
                              (environment if "relish" in left else "") + left + "\n",
                              path=right + "\n", target=target))
    for node in (1, 2):
        section = ("4.3", "4.4")[node - 1]
        run(node, section, f"node {node + 1} joins", join_command(guide, node, addresses))
        steps.append(Step("file", node, section, f"node {node + 1}'s node.toml",
                          node_config(guide, node, addresses, extra_toml), path="/etc/reliaburger/node.toml"))
        steps.append(Step("file", node, section, f"node {node + 1}'s unit", unit_file(guide, node),
                          path="/etc/systemd/system/reliaburger.service"))
        run(node, section, "start Bun", block(found, section, "sh", "enable --now"))
    if until == "4":
        return steps
    run(0, "6.1", "relish nodes", block(found, "6.1", "sh"), retry=180, managed=True)
    run(0, "6.2", "relish council", block(found, "6.2", "sh"), retry=60, managed=True)
    run(0, "6.3", "relish status", block(found, "6.3", "sh"), retry=60, managed=True)
    steps.append(Step("userfile", 0, "7.1", "hello.toml", block(found, "7.1", "toml", "[app.hello]"),
                      path="hello.toml"))
    run(0, "7.2", "relish apply", block(found, "7.2", "sh"), retry=60, managed=True)
    for index, command in enumerate(joined(block(found, "7.3", "sh", "relish apps") +
                                           block(found, "7.3", "sh", "relish inspect"))):
        run(0, "7.3", command, command + "\n", retry=60, managed=True)
    for command in joined(block(found, "7.4", "sh", "curl")):
        command = substitute_addresses(command, addresses)
        run(0, "7.4", command, command + " | grep -q 'Reliaburger multi-node cluster is running'\n", retry=300)
    return steps


def render(steps, out):
    """Write each step's text, and steps.tsv, under OUT."""
    out.mkdir(parents=True, exist_ok=True)
    rows = []
    for number, step in enumerate(steps, 1):
        name = f"{number:03d}-{step.kind}.txt"
        (out / name).write_text(step.text)
        extra = ""
        if step.kind == "pipe":
            (out / f"{number:03d}-receive.txt").write_text(step.path)
            extra = f"{step.target + 1}\t{number:03d}-receive.txt"
        elif step.path:
            extra = step.path
        label = step.label.replace("\t", " ").replace("\n", " ")
        rows.append(f"{number:03d}\t{step.kind}\t{step.node + 1}\t{step.section}\t{step.retry}\t{label}\t{name}"
                    + (f"\t{extra}" if extra else ""))
    (out / "steps.tsv").write_text("\n".join(rows) + "\n")


def fingerprint(init_output):
    match = re.search(r"Root CA:\s+(sha256:[0-9a-f]{64})", init_output)
    if not match:
        raise ValueError("relish init printed no sha256: root CA fingerprint")
    return match.group(1)


def voters(status):
    """(answering, total) from `relish status`'s council line, or None."""
    match = re.search(r"(\d+)/(\d+) voters", status)
    return (int(match.group(1)), int(match.group(2))) if match else None


def ready_instances(apps_json):
    return sum(1 for instance in json.loads(apps_json) if instance.get("state") in ("ready", "running"))


def check_installed(record, name, digest):
    """Problems with an installed binary whose SHA-256 is DIGEST, against the
    candidate record's asset NAME; empty when it's the candidate's."""
    assets = json.loads(Path(record).read_text()).get("assets", {})
    if name not in assets:
        return [f"{record} names no {name}"]
    if assets[name]["sha256"] != digest:
        return [f"{name}: installed SHA-256 {digest}, candidate {assets[name]['sha256']}"]
    return []


def option(arguments, name, default=None):
    if name in arguments:
        return arguments[arguments.index(name) + 1]
    if default is None:
        raise SystemExit(f"by_hand.py: {name} is required")
    return default


def main(arguments):
    if not arguments:
        print(__doc__, file=sys.stderr)
        return 2
    command, rest = arguments[0], arguments[1:]
    if command == "render":
        guide = Path(rest[0]).read_text()
        extra = option(rest, "--extra-toml", "")
        steps = plan(guide, option(rest, "--addresses").split(","), option(rest, "--version"),
                     option(rest, "--base-url"), Path(extra).read_text() if extra else "",
                     option(rest, "--until", "") or None)
        render(steps, Path(rest[1]))
        return 0
    if command == "fingerprint":
        print(fingerprint(Path(rest[0]).read_text()))
        return 0
    if command == "voters":
        found = voters(Path(rest[0]).read_text())
        if found is None:
            return 1
        print(*found)
        return 0
    if command == "ready":
        print(ready_instances(Path(rest[0]).read_text()))
        return 0
    if command == "installed":
        problems = check_installed(rest[0], rest[1], rest[2])
        for problem in problems:
            print(problem, file=sys.stderr)
        return 1 if problems else 0
    print(f"by_hand.py: unknown command {command}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
