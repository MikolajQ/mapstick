#!/bin/sh
# SPDX-FileCopyrightText: 2026 Mikołaj
# SPDX-License-Identifier: GPL-3.0-only
#
# Builds MapStick.app and MapStick-<version>-macos-universal.dmg from one or
# more release binaries (several, e.g. aarch64 and x86_64, are joined into a
# universal binary with lipo).
#
# The app is signed ad hoc only: there is no Developer ID, so Gatekeeper asks
# the user to confirm the first launch. The icon is built from the PNGs in
# packaging/icons; the SVG cannot be rasterized with the stock tools.
#
# Usage: bundle.sh <version> <out dir> <binary>...
# Needs: lipo, iconutil, sips, codesign, hdiutil (all stock macOS).
set -eu

if [ "$#" -lt 3 ]; then
    echo "usage: $0 <version> <out dir> <binary>..." >&2
    exit 2
fi
version=$1
out=$2
shift 2
here=$(cd "$(dirname "$0")" && pwd)
icons=$here/../icons
root=$here/../..

# CFBundleVersion wants dotted numbers only: 0.1.2-rc1 becomes 0.1.2.
plist_version=$(printf '%s\n' "$version" | grep -oE '^[0-9]+(\.[0-9]+)*' || true)
if [ -z "$plist_version" ]; then
    echo "version '$version' does not start with a number" >&2
    exit 1
fi

mkdir -p "$out"
app=$out/MapStick.app
dmg=$out/MapStick-$version-macos-universal.dmg
rm -rf "$app" "$dmg"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

if [ "$#" -eq 1 ]; then
    cp "$1" "$app/Contents/MacOS/mapstick"
else
    lipo -create -output "$app/Contents/MacOS/mapstick" "$@"
fi
chmod 0755 "$app/Contents/MacOS/mapstick"

iconset=$work/mapstick.iconset
mkdir "$iconset"
cp "$icons/mapstick-16.png"  "$iconset/icon_16x16.png"
cp "$icons/mapstick-32.png"  "$iconset/icon_16x16@2x.png"
cp "$icons/mapstick-32.png"  "$iconset/icon_32x32.png"
cp "$icons/mapstick-64.png"  "$iconset/icon_32x32@2x.png"
cp "$icons/mapstick-128.png" "$iconset/icon_128x128.png"
cp "$icons/mapstick-256.png" "$iconset/icon_128x128@2x.png"
cp "$icons/mapstick-256.png" "$iconset/icon_256x256.png"
cp "$icons/mapstick-512.png" "$iconset/icon_256x256@2x.png"
cp "$icons/mapstick-512.png" "$iconset/icon_512x512.png"
sips -z 1024 1024 "$icons/mapstick-512.png" --out "$iconset/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$iconset" -o "$app/Contents/Resources/mapstick.icns"

sed "s/@VERSION@/$plist_version/g" "$here/Info.plist" > "$app/Contents/Info.plist"

codesign --force --deep --sign - "$app"

stage=$work/stage
mkdir "$stage"
cp -R "$app" "$stage/MapStick.app"
ln -s /Applications "$stage/Applications"
cp "$root/LICENSE" "$stage/LICENSE"
# hdiutil randomly fails with "Resource busy" on GitHub macOS runners, so retry.
# Commands in an `if` condition do not trip `set -e`.
attempt=1
until hdiutil create -volname MapStick -srcfolder "$stage" -format UDZO -ov "$dmg"; do
    if [ "$attempt" -ge 5 ]; then
        echo "error: hdiutil create failed after $attempt attempts" >&2
        exit 1
    fi
    attempt=$((attempt + 1))
    echo "hdiutil create failed, retrying (attempt $attempt of 5)..." >&2
    sleep 5
done

hdiutil verify "$dmg"

ls -ld "$app" "$dmg"
