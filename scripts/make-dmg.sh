#!/bin/sh
# Build NiumaTerm.dmg containing NiumaTerm.app, an /Applications link, and the
# recorded Finder window layout (assets/macos/dmg-DS_Store).
#
# Usage:
#   scripts/make-dmg.sh <NiumaTerm.app> <out.dmg>   build from recorded layout
#   scripts/make-dmg.sh --arrange <NiumaTerm.app>   re-record layout on macOS
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
volume=NiumaTerm
layout=$root/assets/macos/dmg-DS_Store

arrange=no
if [ "${1:-}" = "--arrange" ]; then
  arrange=yes
  shift
fi

app=${1:?usage: make-dmg.sh [--arrange] <NiumaTerm.app> [out.dmg]}
out=${2:-}
if [ "$arrange" = no ] && [ -z "$out" ]; then
  echo "usage: make-dmg.sh <NiumaTerm.app> <out.dmg>" >&2
  exit 2
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/.background"

# Combine 1x and 2x PNGs into a single multi-resolution TIFF for Retina displays.
tiffutil -cathidpicheck \
  "$root/assets/macos/dmg-background.png" \
  "$root/assets/macos/dmg-background@2x.png" \
  -out "$stage/.background/background.tiff" >/dev/null

# Use ditto to preserve extended attributes and nested code signatures.
ditto "$app" "$stage/NiumaTerm.app"
ln -s /Applications "$stage/Applications"

if [ "$arrange" = no ]; then
  [ -f "$layout" ] || { echo "no recorded layout at $layout; run --arrange first" >&2; exit 1; }
  cp "$layout" "$stage/.DS_Store"
  rm -f "$out"
  hdiutil create -srcfolder "$stage" -volname "$volume" -fs APFS \
    -format UDZO -imagekey zlib-level=9 "$out" >/dev/null
  echo "$out"
  exit 0
fi

work=/tmp/NiumaTerm-dmg
rm -rf "$work"
mkdir -p "$work"
rw=$work/rw.dmg
hdiutil create -srcfolder "$stage" -volname "$volume" -fs APFS \
  -format UDRW -size 200m "$rw" >/dev/null

device=$(hdiutil attach -readwrite -noverify -noautoopen "$rw" | grep -o '/dev/disk[0-9]*' | head -1)
mount=/Volumes/$volume

osascript <<APPLESCRIPT
tell application "Finder"
    tell disk "$volume"
        open
        set current view of container window to icon view
        set toolbar visible of container window to false
        set statusbar visible of container window to false
        set the bounds of container window to {200, 120, 860, 546}
        set options to the icon view options of container window
        set arrangement of options to not arranged
        set icon size of options to 128
        set text size of options to 13
        set background picture of options to POSIX file "$mount/.background/background.tiff"
        set position of item "NiumaTerm.app" of container window to {165, 155}
        set position of item "Applications" of container window to {495, 155}
        close
        open
        update without registering applications
        delay 3
    end tell
end tell
APPLESCRIPT

if ! strings "$mount/.DS_Store" 2>/dev/null | grep -q backgroundImageAlias; then
  echo "the window has no background picture; the arrangement did not take" >&2
  hdiutil detach "$device" >/dev/null 2>&1 || true
  exit 1
fi

cp "$mount/.DS_Store" "$layout"
sync
hdiutil detach "$device" >/dev/null
rm -rf "$work"

echo "recorded $layout"
