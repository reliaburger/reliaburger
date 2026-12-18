#!/usr/bin/env python3
"""The appliance's own runc (#2909): one pinned upstream release, built from
source in the image build.

    runc_pin.py version <image dir>
    runc_pin.py config <image dir>
    runc_pin.py installed <image dir> <runc --version output, a file or ->
    runc_pin.py manifest <manifest>...
    runc_pin.py newer <image dir> <upstream release tag>...

The pin is RUNC_VERSION and RUNC_SHA256 in the Environment= of
<image dir>/mkosi.conf: mkosi hands both to mkosi.prepare.chroot, which
fetches the release's runc.tar.xz and checks it, and to mkosi.build.chroot,
which builds it against the image's libseccomp. `version` prints the pinned
version.

`config` fails unless the pin is well formed, no config (any profile's)
installs Ubuntu's runc package, Packages= names libseccomp2, BuildPackages=
names what the build needs, and both scripts are there and executable.

`installed` fails unless the output's first line is `runc version <pin>`:
what a built image's runc says it is.

`manifest` reads the JSON manifests mkosi writes beside a built image and
fails if Ubuntu's runc package is in one, or libseccomp2 isn't.

`newer` compares the pin with upstream's release tags (`gh release list -R
opencontainers/runc`). It fails when a newer patch release of the pinned
series is out, and names the newer series without failing.
"""

import json
import os
import re
import sys
from pathlib import Path

# What mkosi.build.chroot needs in the build overlay. golang-go recommends
# gcc, libc6-dev and pkgconf rather than depending on them, and mkosi
# installs no recommends. cgo compiles runc's nsenter with gcc, and finds
# libseccomp through pkg-config.
BUILD_PACKAGES = ("golang-go", "libseccomp-dev", "gcc", "libc6-dev", "make", "pkgconf", "xz-utils")
SCRIPTS = ("mkosi.prepare.chroot", "mkosi.build.chroot")
VERSION = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
SHA256 = re.compile(r"^[0-9a-f]{64}$")
TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")


def config_files(image):
    yield image / "mkosi.conf"
    yield from sorted((image / "mkosi.conf.d").glob("*.conf"))


def settings(path):
    """{(section, key): [word, ...]} for one mkosi config file. Values
    continue on indented lines, separated by commas or whitespace."""
    found = {}
    section = key = None
    for raw in path.read_text().splitlines():
        line = raw.split("#", 1)[0].rstrip()
        if not line.strip():
            continue
        if line.startswith("[") and line.endswith("]"):
            section, key = line[1:-1], None
            continue
        if raw[:1].isspace() and key is not None:
            value = line
        elif "=" in line:
            key, value = (part.strip() for part in line.split("=", 1))
        else:
            continue
        words = [w for w in re.split(r"[,\s]+", value) if w]
        found.setdefault((section, key), []).extend(words)
    return found


def pin(image):
    """RUNC_VERSION and RUNC_SHA256 from mkosi.conf's Environment=, or None
    for either that isn't there."""
    words = settings(Path(image) / "mkosi.conf").get(("Build", "Environment"), [])
    environment = dict(w.split("=", 1) for w in words if "=" in w)
    return environment.get("RUNC_VERSION"), environment.get("RUNC_SHA256")


def check_config(image):
    image = Path(image)
    version, sha = pin(image)
    problems = []
    if version is None or not VERSION.match(version):
        problems.append(f"mkosi.conf: Environment= needs RUNC_VERSION=<x.y.z>, not {version!r}")
    if sha is None or not SHA256.match(sha):
        problems.append(f"mkosi.conf: Environment= needs RUNC_SHA256=<64 lowercase hex>, not {sha!r}")
    packages, build_packages = set(), set()
    for path in config_files(image):
        found = settings(path)
        if "runc" in found.get(("Content", "Packages"), []):
            problems.append(f"{path.name}: Packages= installs Ubuntu's runc; the image builds its own")
        packages.update(found.get(("Content", "Packages"), []))
        build_packages.update(found.get(("Content", "BuildPackages"), []))
    if "libseccomp2" not in packages:
        problems.append("Packages= doesn't name libseccomp2, which the image's runc links against")
    problems += [f"BuildPackages= doesn't name {p}" for p in BUILD_PACKAGES if p not in build_packages]
    for script in SCRIPTS:
        if not os.access(image / script, os.X_OK):
            problems.append(f"{script} is missing or not executable")
    for problem in problems:
        print(f"{image}: {problem}")
    if not problems:
        print(f"{image}: runc {version} from source, {sha}")
    return 1 if problems else 0


def check_installed(image, source):
    version, _ = pin(image)
    output = sys.stdin.read() if source == "-" else Path(source).read_text()
    first = next((line.strip() for line in output.splitlines() if line.strip()), "")
    if first == f"runc version {version}":
        print(f"runc {version}, as pinned")
        return 0
    print(f"pinned runc {version}, but runc --version says {first!r}")
    return 1


def check_manifests(paths):
    failed = False
    for path in paths:
        names = {p["name"] for p in json.loads(Path(path).read_text()).get("packages", [])}
        problems = []
        if "runc" in names:
            problems.append("has Ubuntu's runc package, ahead of the image's own on the PATH")
        if "libseccomp2" not in names:
            problems.append("has no libseccomp2, which the image's runc links against")
        for problem in problems:
            print(f"{path}: {problem}")
        failed = failed or bool(problems)
        if not problems:
            print(f"{path}: no runc package; libseccomp2 for the image's own")
    return 1 if failed else 0


def check_newer(image, tags):
    version, _ = pin(image)
    pinned = tuple(int(part) for part in VERSION.match(version).groups())
    releases = sorted({tuple(int(part) for part in m.groups())
                       for m in map(TAG.match, tags) if m})
    patches = [r for r in releases if r[:2] == pinned[:2] and r > pinned]
    series = {}
    for release in releases:
        if release[:2] > pinned[:2]:
            series[release[:2]] = release
    for release in patches:
        print(f"runc {'.'.join(map(str, release))} is out: bump RUNC_VERSION and "
              f"RUNC_SHA256 in mkosi.conf from {version}")
    for release in series.values():
        print(f"runc {'.'.join(map(str, release))} is the newest of a newer series than {version}")
    if not patches and not series:
        print(f"runc {version} is the newest release")
    return 1 if patches else 0


def main(args):
    if args[:1] == ["version"] and len(args) == 2:
        print(pin(args[1])[0])
        return 0
    if args[:1] == ["config"] and len(args) == 2:
        return check_config(args[1])
    if args[:1] == ["installed"] and len(args) == 3:
        return check_installed(args[1], args[2])
    if args[:1] == ["manifest"] and len(args) > 1:
        return check_manifests(args[1:])
    if args[:1] == ["newer"] and len(args) > 2:
        return check_newer(args[1], args[2:])
    print(__doc__.split("\n\n")[1])
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
