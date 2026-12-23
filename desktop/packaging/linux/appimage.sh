#!/bin/bash
# Builds LumaArcadePlayer-linux.AppImage: one file with the player and the web
# engine it shows the site with, so nothing has to be installed. Runs in the
# container next to this (Dockerfile), or on Ubuntu 22.04 with its packages:
#   appimage.sh <output folder>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
desktop=$(cd "$here/../.." && pwd)
mkdir -p "$1"
out=$(cd "$1" && pwd)
target=${CARGO_TARGET_DIR:-$desktop/target}
lib=/usr/lib/x86_64-linux-gnu

(cd "$desktop" && cargo build --release --locked -p luma-arcade)

work=$(mktemp -d)
app=$work/AppDir
mkdir -p "$app/usr/bin" "$app/usr/lib/x86_64-linux-gnu/webkit2gtk-4.1/injected-bundle" "$app/usr/lib/gio/modules" "$app/usr/share/glib-2.0/schemas"
install -m755 "$target/release/luma-arcade" "$app/usr/bin/luma-arcade"
strip --strip-debug "$app/usr/bin/luma-arcade"

# The tool that finds the libraries a program needs and leaves out those every
# desktop has its own of (graphics drivers, X11, sound).
tool=$work/linuxdeploy
curl -fsSL --retry 3 -o "$tool" https://github.com/linuxdeploy/linuxdeploy/releases/download/1-alpha-20250213-2/linuxdeploy-x86_64.AppImage
chmod +x "$tool"
export APPIMAGE_EXTRACT_AND_RUN=1 NO_STRIP=1

# WebKit's helper programs, and what it loads by itself: TLS for https.
webkit=$app$lib/webkit2gtk-4.1
cp "$lib"/webkit2gtk-4.1/WebKit{Network,Web}Process "$webkit/"
cp "$lib"/webkit2gtk-4.1/injected-bundle/*.so "$webkit/injected-bundle/"
cp "$lib"/gio/modules/libgiognutls.so "$app/usr/lib/gio/modules/"
cp /usr/share/glib-2.0/schemas/org.gtk.Settings*.xml /usr/share/glib-2.0/schemas/org.gnome.desktop.interface.gschema.xml "$app/usr/share/glib-2.0/schemas/" 2>/dev/null || true
glib-compile-schemas "$app/usr/share/glib-2.0/schemas"

cp "$here/luma-arcade.desktop" "$work/"
install -D "$desktop/crates/luma-arcade/assets/luma-star-256.png" "$work/icon/luma-arcade.png"
"$tool" --appdir "$app" \
  --executable "$app/usr/bin/luma-arcade" \
  --library "$lib/libxkbcommon-x11.so.0" \
  --deploy-deps-only "$webkit" \
  --deploy-deps-only "$webkit/injected-bundle" \
  --deploy-deps-only "$app/usr/lib/gio/modules" \
  --desktop-file "$work/luma-arcade.desktop" --icon-file "$work/icon/luma-arcade.png" \
  --custom-apprun "$here/AppRun"

# The graphics drivers of the PC need its own, newer copies of these. Ours are
# only for one that has none (AppRun).
mkdir "$app/usr/lib/if-missing"
mv "$app"/usr/lib/libwayland-*.so* "$app/usr/lib/if-missing/"
# WebKit looks for its helpers in /usr/lib/...: here that is relative to the
# folder AppRun starts it in. (Same length, so the file stays valid.)
find "$app/usr/lib" -name 'libwebkit2gtk-4.1.so*' -type f -exec sed -i 's|/usr/lib/x86_64-linux-gnu/webkit2gtk|././/lib/x86_64-linux-gnu/webkit2gtk|g' {} +
cp "$desktop/LICENSE" "$app/usr/share/LICENSE-luma-arcade"

pack=$work/appimagetool
curl -fsSL --retry 3 -o "$pack" https://github.com/AppImage/appimagetool/releases/download/1.9.0/appimagetool-x86_64.AppImage
chmod +x "$pack"
ARCH=x86_64 "$pack" --no-appstream "$app" "$out/LumaArcadePlayer-linux.AppImage"
rm -rf "$work"
ls -la "$out/LumaArcadePlayer-linux.AppImage"
