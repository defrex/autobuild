#!/usr/bin/env bash
# Regenerates the landing page's TUI videos and posters from the recording scripts in
# scenes/: each <scene>-<size>.json is recorded with `ab ui --fixture --record` and
# rasterized by tui_video.py into src/assets/<scene>-<size>.{mp4,png}.
#
#   scripts/tui-videos.sh [AB_BINARY]   (default: ab on PATH)
set -euo pipefail
cd "$(dirname "$0")/.."
AB="${1:-ab}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
for scene in scenes/*.json; do
  name="$(basename "$scene" .json)"
  "$AB" ui --fixture --record "$scene" --out "$tmp/$name.cast"
  python3 scripts/tui_video.py "$tmp/$name.cast" "src/assets/$name"
done
