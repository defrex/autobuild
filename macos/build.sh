#!/bin/bash
set -euo pipefail
cd "$(dirname "$0")/.."
if [[ $(uname -s) != Darwin ]]; then
    echo "Building Autobuild.app requires macOS and Xcode." >&2
    exit 1
fi

# Ghostty 1.4.0. Use the header and static library from the same checkout.
revision=83fb95624b0439ee660c2679b43b38c8b63769cd
ghostty="$PWD/target/ghostty-$revision"
if [[ ! -d "$ghostty/.git" ]]; then
    git clone --depth 1 --branch v1.4.0 https://github.com/ghostty-org/ghostty.git "$ghostty"
fi
[[ $(git -C "$ghostty" rev-parse HEAD) == "$revision" ]] || exit 1
(
    cd "$ghostty"
    zig build -Doptimize=ReleaseFast -Demit-xcframework=true -Dxcframework-target=native \
        -Demit-macos-app=false -Demit-docs=false -Di18n=false
)
cargo build --locked --release --target-dir target --features autobuild/desktop-launcher

stage=$(mktemp -d "$PWD/target/app.XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
app="$stage/Autobuild.app"
bin="$app/Contents/MacOS"
resources="$app/Contents/Resources"
mkdir -p "$bin" "$resources"
cp macos/Info.plist "$app/Contents/"
version=$(target/release/ab --version | awk '{print $NF}')
plutil -insert CFBundleShortVersionString -string "$version" "$app/Contents/Info.plist"
plutil -insert CFBundleVersion -string "${version%%-*}" "$app/Contents/Info.plist"
cp target/release/{ab,ab-forge-github,ab-tickets-github,ab-tickets-linear} "$bin/"
cp macos/launch.sh macos/Autobuild.icns LICENSE "$resources/"
cp "$ghostty/LICENSE" "$resources/Ghostty-LICENSE"
cp -R "$ghostty"/zig-out/share/{ghostty,terminfo} "$resources/"

xcrun clang -fobjc-arc -mmacosx-version-min=13.0 -O2 -Wall -I"$ghostty/include" \
    macos/main.m "$ghostty"/macos/GhosttyKit.xcframework/macos-*/*.a \
    -framework Cocoa -framework Carbon -framework Metal -framework QuartzCore \
    -framework CoreText -framework CoreVideo -framework IOKit -framework IOSurface \
    -framework CoreGraphics -framework UniformTypeIdentifiers -lc++ -lz -o "$bin/Autobuild"
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"
rm -rf target/Autobuild.app
mv "$app" target/
echo "Built $PWD/target/Autobuild.app"
