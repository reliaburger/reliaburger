#!/usr/bin/env bash
# countersign-bun.sh <lab-dir> <bun> [<release .sig>]: sign a release-signed
# bun with the lab's operator key, for `relish upgrade start --binary` (#3101).
#
# A cluster bun upgrade needs two signatures: the release key's, which comes
# with the binary in <bun>.sig, and the operator's, checked against each
# node's [upgrades] external_signing_key. run-lab.sh's claim made the
# operator key in <lab-dir>/operator-key and put its public half on every
# node; this adds its signature, writing <bun>.lab.sig and leaving the
# release envelope as it is. The key never leaves the Mac.
set -euo pipefail
usage="usage: countersign-bun.sh <lab-dir> <bun> [<release .sig>]"
[ $# -ge 2 ] || { echo "$usage" >&2; exit 2; }
lab=$(cd "$1" && pwd)
bun=$2
sig=${3:-$bun.sig}
key=$lab/operator-key/release.key
[ -s "$key" ] || {
    echo "countersign-bun.sh: no operator key at $key: claim the lab with run-lab.sh first (its claim makes the key and gives the nodes its public half)" >&2
    exit 1
}
[ -f "$bun" ] || { echo "countersign-bun.sh: no binary at $bun" >&2; exit 1; }
[ -f "$sig" ] || { echo "countersign-bun.sh: no release envelope at $sig (a release's bun-linux-<arch>.sig)" >&2; exit 1; }
"$lab/relish" dev countersign-binary --external-key "$key" --sig "$sig" --out "$bun.lab.sig" "$bun"
echo "now: relish upgrade start --binary $bun --sig $bun.lab.sig"
