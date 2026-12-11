#!/usr/bin/env bash
# Regenerates the landing page's TUI captures from the recording scripts in scenes/: each
# <scene>-<size>.json is played with `ab ui --fixture --record` and its final screen is
# rasterized by tui_screen.py into src/assets/<scene>-<size>.png.
#
#   scripts/tui-screens.sh [AB_BINARY]   (default: ab on PATH)
set -euo pipefail
cd "$(dirname "$0")/.."
AB="${1:-ab}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
for scene in scenes/*.json; do
  name="$(basename "$scene" .json)"
  "$AB" ui --fixture --record "$scene" --out "$tmp/$name.cast"
  python3 scripts/tui_screen.py "$tmp/$name.cast" "src/assets/$name.png"
done
