#!/usr/bin/env bash
# Fetch Pebble, Let's Encrypt's test ACME CA, and its DNS test server for the
# ACME integration tests (#1667), and print the directory holding them.
#
# The release is pinned, and each archive's SHA-256 is checked before it is
# unpacked. Binaries are cached under $PEBBLE_CACHE (default
# ~/.cache/reliaburger/pebble/<version>), so a second run downloads nothing.
#
#   scripts/pebble/fetch.sh            # prints the directory
#   RELIABURGER_PEBBLE_DIR=$(scripts/pebble/fetch.sh) cargo nextest run \
#     --test acme_pebble --run-ignored=only
set -euo pipefail

VERSION=v2.10.3
BASE="https://github.com/letsencrypt/pebble/releases/download/${VERSION}"

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) PLATFORM=darwin-arm64 ;;
  Linux-x86_64) PLATFORM=linux-amd64 ;;
  Linux-aarch64 | Linux-arm64) PLATFORM=linux-arm64 ;;
  *)
    echo "fetch.sh: no pinned Pebble build for $(uname -s)-$(uname -m)" >&2
    exit 1
    ;;
esac

# SHA-256 of each pinned archive, from the release's assets.
checksum() {
  case "$1" in
    pebble-darwin-arm64.tar.gz) echo 4d829e2bcb4541e6d4ecd0a9cf3d1350e83699d8929a51bba5cb500aef599096 ;;
    pebble-linux-amd64.tar.gz) echo 7e33cf3e426b67e9e647c44e8cc91683caa8ab331f7a99e5e27fcee291c4c7e2 ;;
    pebble-linux-arm64.tar.gz) echo 1dc8fa9b1dd68529eb62fe685d3a40d5929cea8a17fefbff0940aed0901a1a47 ;;
    pebble-challtestsrv-darwin-arm64.tar.gz) echo e1153fa0f723d5c55779225c5762c93c9290fcaafdab816cd4f9afdc2ce67796 ;;
    pebble-challtestsrv-linux-amd64.tar.gz) echo 00b2c5ef525cd8ad56cda898a7cac6169a10b0fd3f2a7456fe0cec92e7b36cb6 ;;
    pebble-challtestsrv-linux-arm64.tar.gz) echo 3e8af6b09afbe06f8274caeeabccf4972fd433226d6592e6cc7bf90006cc1982 ;;
    *) return 1 ;;
  esac
}

CACHE="${PEBBLE_CACHE:-${HOME}/.cache/reliaburger/pebble/${VERSION}}"
mkdir -p "${CACHE}"

for binary in pebble pebble-challtestsrv; do
  if [ -x "${CACHE}/${binary}" ]; then
    continue
  fi
  archive="${binary}-${PLATFORM}.tar.gz"
  expected="$(checksum "${archive}")"
  work="$(mktemp -d)"
  trap 'rm -rf "${work:?}"' EXIT
  curl --fail --silent --show-error --location --retry 3 \
    --output "${work}/${archive}" "${BASE}/${archive}"
  actual="$( (sha256sum "${work}/${archive}" 2>/dev/null || shasum -a 256 "${work}/${archive}") | cut -d' ' -f1)"
  if [ "${actual}" != "${expected}" ]; then
    echo "fetch.sh: ${archive} has SHA-256 ${actual}, expected ${expected}" >&2
    exit 1
  fi
  tar -xzf "${work}/${archive}" -C "${work}"
  found="$(find "${work}" -type f -name "${binary}" | head -n 1)"
  if [ -z "${found}" ]; then
    echo "fetch.sh: ${archive} holds no ${binary}" >&2
    exit 1
  fi
  install -m 0755 "${found}" "${CACHE}/${binary}"
  rm -rf "${work:?}"
  trap - EXIT
done

echo "${CACHE}"
