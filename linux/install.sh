#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
app="$data/autobuild/desktop"
id=run.autobuild.Autobuild
prefix=${GHOSTTY_PREFIX:-/usr}

command -v zenity >/dev/null || { echo "Install Zenity for the folder picker." >&2; exit 1; }
if [[ ! -x $prefix/bin/ghostty || ! -d $prefix/share/ghostty ]]; then
    echo "Set GHOSTTY_PREFIX to a Ghostty installation with bin/ghostty and share/ghostty." >&2
    exit 1
fi
cargo build --release --locked --target-dir target --features autobuild/desktop-launcher
install -d "$app/bin" "$app/share" "$data/applications" "$data/icons/hicolor/scalable/apps"
install -m755 linux/autobuild "$app/"
install -m755 target/release/{ab,ab-forge-github,ab-tickets-github,ab-tickets-linear} "$prefix/bin/ghostty" "$app/bin/"
cp -R "$prefix/share/ghostty" "$app/share/"
if [[ -d $prefix/share/terminfo/x ]]; then
    install -Dm644 "$prefix/share/terminfo/x/xterm-ghostty" "$app/share/terminfo/x/xterm-ghostty"
fi
install -m644 LICENSE "$app/"
install -m644 "$prefix/share/licenses/ghostty/LICENSE" "$app/Ghostty-LICENSE"
install -m644 linux/icon.svg "$data/icons/hicolor/scalable/apps/$id.svg"
# Desktop Exec uses field codes and its own quoting rules.
exec_path=${app//%/%%}
exec_path=$(printf '%s' "$exec_path" | sed 's/[\\"$`]/\\\\&/g')
cat > "$data/applications/$id.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Autobuild
Comment=Open an Autobuild repository
Exec="$exec_path/autobuild" %f
Icon=$id
Terminal=false
StartupWMClass=$id
Categories=Development;
DESKTOP
echo "Installed $app/autobuild"
