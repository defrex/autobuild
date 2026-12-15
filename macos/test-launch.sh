#!/bin/bash
# Exercise the shell boundary without requiring a window server or Ghostty.
set -euo pipefail
cd "$(dirname "$0")/.."
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
root=$(cd "$root" && pwd -P)
export AUTOBUILD_LAUNCHER="$PWD/macos/launch.sh"
export AUTOBUILD_FOLDER="$root/Developer's "'$(touch unexpected) $HOME; 日本語'
export AUTOBUILD_BINARY="$root/Autobuild App/ab"
mkdir -p "$AUTOBUILD_FOLDER" "$(dirname "$AUTOBUILD_BINARY")"
cat > "$AUTOBUILD_BINARY" <<'AB'
#!/bin/bash
set -eu
[[ $# == 2 && $1 == up && $2 == "--choose=$AUTOBUILD_FOLDER" ]]
pwd -P > "$RESULT"
AB
chmod +x "$AUTOBUILD_BINARY"
export RESULT="$root/result"
cd "$root"
launch() {
    /bin/bash --noprofile --norc -c 'exec -l /bin/bash --noprofile --norc "$AUTOBUILD_LAUNCHER"'
}
launch
[[ $(cat "$RESULT") == "$AUTOBUILD_FOLDER" && ! -e unexpected ]]
rm "$RESULT"
AUTOBUILD_FOLDER="$root/missing"
if launch 2>/dev/null || [[ -e "$RESULT" ]]; then
    echo "Missing folder did not prevent launch" >&2
    exit 1
fi
