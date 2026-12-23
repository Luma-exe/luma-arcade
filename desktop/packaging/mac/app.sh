#!/bin/bash
# Builds LumaArcadePlayer-mac.zip: Luma Arcade.app for Apple and Intel Macs.
# Run on a Mac with Xcode's command line tools, Rust and CMake:
#   app.sh <output folder>
# It is signed "ad hoc" (Apple silicon runs nothing unsigned), not by an Apple
# developer account, so macOS asks before the first start.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
desktop=$(cd "$here/../.." && pwd)
mkdir -p "$1"
out=$(cd "$1" && pwd)
target=${CARGO_TARGET_DIR:-$desktop/target}
export MACOSX_DEPLOYMENT_TARGET=12.0

cd "$desktop"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
for arch in aarch64-apple-darwin x86_64-apple-darwin; do
  rustup target add "$arch"
  cargo build --release --locked -p luma-arcade --target "$arch"
done

work=$(mktemp -d)
app="$work/Luma Arcade.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create -output "$app/Contents/MacOS/luma-arcade" "$target"/{aarch64,x86_64}-apple-darwin/release/luma-arcade
strip -S "$app/Contents/MacOS/luma-arcade"
sed "s/__VERSION__/$version/" "$here/Info.plist" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
cp LICENSE "$app/Contents/Resources/"

icons="$work/luma-arcade.iconset"
mkdir "$icons"
for size in 16 32 128 256; do
  sips -z $size $size crates/luma-arcade/assets/luma-star-256.png --out "$icons/icon_${size}x${size}.png" > /dev/null
done
cp "$icons/icon_32x32.png" "$icons/icon_16x16@2x.png"
cp "$icons/icon_256x256.png" "$icons/icon_128x128@2x.png"
iconutil -c icns -o "$app/Contents/Resources/luma-arcade.icns" "$icons"

codesign --force --sign - "$app"
codesign --verify --strict "$app"
rm -f "$out/LumaArcadePlayer-mac.zip"
ditto -c -k --keepParent "$app" "$out/LumaArcadePlayer-mac.zip"
ls -la "$out/LumaArcadePlayer-mac.zip"
