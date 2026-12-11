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
CARGO_PROFILE_DEV_DEBUG=0 cargo build --locked --manifest-path "$tmp/Cargo.toml" \
  --target-dir "$tmp/target" --bin ab
AB="$tmp/target/debug/ab"

for scene in scenes/*.json; do
  name="$(basename "$scene" .json)"
  "$AB" ui --fixture --record "$scene" --out "$tmp/$name.cast"
  python3 scripts/tui_screen.py "$tmp/$name.cast" "src/assets/$name.png"
done
