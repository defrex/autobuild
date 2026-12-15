#!/usr/bin/env bash
# Run the actual command supplied to Ghostty without opening any windows.
set -euo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
app="$tmp/Autobuild's app"
export RESULT="$tmp/result" PICK="$tmp/"'$(touch unexpected) 日本語' PATH="$tmp:$PATH"
mkdir -p "$app/bin" "$PICK"
cp "$(dirname "$0")/autobuild" "$app/"
cat > "$tmp/zenity" <<'PICKER'
#!/bin/bash
[[ $1 == --file-selection && $2 == --directory ]] || exit 2
echo "$PICK"
exit "${STATUS:-0}"
PICKER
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
[[ $# == 1 && $1 == ui ]] || exit 2
pwd -P > "$RESULT"
CLI
chmod +x "$tmp/zenity" "$app/bin/"*
cd "$tmp"
STATUS=1 "$app/autobuild"
[[ ! -e $RESULT ]]
"$app/autobuild"
[[ $(cat "$RESULT") == "$PICK" && ! -e unexpected ]]
STATUS=2 "$app/autobuild" "$tmp"
[[ $(cat "$RESULT") == "$tmp" ]]
rm "$RESULT"
if "$app/autobuild" "$tmp/missing" 2>/dev/null || [[ -e $RESULT ]]; then exit 1; fi
