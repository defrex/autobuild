#!/usr/bin/env bash
# Regenerates the landing page's TUI captures from the recording scripts in scenes/: each
# <scene>-<size>.json is played with `ab ui --fixture --record` and its final screen is
# rasterized by tui_screen.py into src/assets/<scene>-<size>.png.
#
#   scripts/tui-screens.sh
set -euo pipefail
cd "$(dirname "$0")/.."
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
# The website has its own story, override rows and build count. Only modify a
# disposable copy of the fixture, leaving the product and its build untouched.
cp -R ../../{Cargo.toml,Cargo.lock,crates,src,skills} "$tmp/"
patch -d "$tmp" -p1 < scripts/website-fixture.patch
sed -i.bak 's/t-103-webhook-retry-backoff/t-103-webhook-pricing/g' "$tmp/src/fixtures.rs"
# Marketing captures show the release version in the header, so drop any
# prerelease suffix (2.2.0-beta.3 -> 2.2.0) from the copy's crate version.
# Both files put it on the line after `name = "autobuild"`.
python3 - "$tmp/Cargo.toml" "$tmp/Cargo.lock" <<'PY'
import re, sys
for path in sys.argv[1:]:
    text = open(path).read()
    text = re.sub(r'(?m)^(name = "autobuild"\nversion = "\d+\.\d+\.\d+)-[^"]*"$', r'\1"', text, count=1)
    open(path, "w").write(text)
PY
CARGO_PROFILE_DEV_DEBUG=0 cargo build --locked --manifest-path "$tmp/Cargo.toml" \
  --target-dir "$tmp/target" --bin ab
AB="$tmp/target/debug/ab"

for scene in scenes/*.json; do
  name="$(basename "$scene" .json)"
  "$AB" ui --fixture --record "$scene" --out "$tmp/$name.cast"
  python3 scripts/tui_screen.py "$tmp/$name.cast" "src/assets/$name.png"
done
