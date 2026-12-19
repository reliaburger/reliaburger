#!/bin/sh
# Two PDFs beside every built deck, printed by headless Chrome from a throwaway
# profile, one slide a page: <name>.pdf is 16:9, <name>-split.pdf is shaped for
# half a Mac screen. Run build.py first, and again after, so the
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
  for view in wide split; do
    pdf="$name.pdf"; [ "$view" = split ] && pdf="$name-split.pdf"
    "$chrome" --headless=new --disable-gpu --no-first-run --user-data-dir="$profile" \
      --no-pdf-header-footer --print-to-pdf="$dir/$pdf" "file://$deck?view=$view" >/dev/null 2>&1
    echo "$pdf"
  done
done
