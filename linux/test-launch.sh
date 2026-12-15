#!/usr/bin/env bash
# Run the actual command supplied to Ghostty without opening any windows.
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
app="$tmp/Autobuild's app"
export RESULT="$tmp/result" PICK="$tmp/"'$(touch unexpected) 日本語' XDG_STATE_HOME="$tmp/state"
mkdir -p "$app/bin" "$PICK"
cp "$(dirname "$0")/autobuild" "$app/"
cat > "$app/bin/ghostty" <<'TERMINAL'
#!/bin/bash
for arg in "$@"; do
    case $arg in
        --command=shell:*) exec /bin/sh -c "${arg#--command=shell:}" ;;
    esac
done
exit 2
TERMINAL
cat > "$app/bin/ab" <<'CLI'
#!/bin/bash
[[ $# == 2 && $1 == up ]] || exit 2
printf '%s' "$2" > "$RESULT"
CLI
chmod +x "$app/bin/"*
cd "$tmp"
"$app/autobuild"
[[ $(cat "$RESULT") == --choose ]]
"$app/autobuild" "$PICK"
[[ $(cat "$RESULT") == "--choose=$PICK" && ! -e unexpected ]]
rm "$RESULT"
if "$app/autobuild" "$tmp/missing" 2>/dev/null || [[ -e $RESULT ]]; then exit 1; fi
