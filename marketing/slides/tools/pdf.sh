#!/bin/sh
# A PDF beside every built deck, printed by headless Chrome from a throwaway
# profile: one slide a page. Run build.py first, and again after, so the
# timeline links the PDFs.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
out="$here/../../docs/website/assets/media"
chrome="${CHROME:-/Applications/Google Chrome.app/Contents/MacOS/Google Chrome}"
profile=$(mktemp -d)
trap 'rm -rf "$profile"' EXIT
for deck in "$out"/*/index.html; do
  dir=$(dirname "$deck"); name=$(basename "$dir")
  [ "$name" = _shared ] && continue
  "$chrome" --headless=new --disable-gpu --no-first-run --user-data-dir="$profile" \
    --no-pdf-header-footer --print-to-pdf="$dir/$name.pdf" "file://$deck" >/dev/null 2>&1
  echo "$name.pdf"
done
