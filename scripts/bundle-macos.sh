#!/bin/sh
# Assemble NiuMaDev.app around a built macOS binary and Sparkle.framework.
#
# Usage:
#   scripts/bundle-macos.sh [--profile release] [--binary PATH] [--out DIR]
#                           [--identifier ID] [--icon ICNS_OR_PNG] [--sign IDENTITY]
#                           [--version VERSION] [--label TAG]
#
# The signing identity defaults to `-` (ad-hoc) for local testing. Distribution
# builds re-sign with a Developer ID identity and notarize before shipping.
set -eu

profile=release
binary=
out=dist
identifier=${NMT_BUNDLE_ID:-io.f32.NiuMaDev}
icon=assets/macos/AppIcon.icns
sign=-
min_macos=13.0
short_version_override=
version_label_override=

while [ $# -gt 0 ]; do
  case $1 in
    --profile) profile=$2; shift 2 ;;
    --binary) binary=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --identifier) identifier=$2; shift 2 ;;
    --icon) icon=$2; shift 2 ;;
    --sign) sign=$2; shift 2 ;;
    --version) short_version_override=$2; shift 2 ;;
    --label) version_label_override=$2; shift 2 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

[ -n "$binary" ] || binary="target/$profile/NiuMaDev"
if [ ! -x "$binary" ]; then
  echo "no executable at $binary; build it first" >&2
  exit 1
fi

if ! lipo -archs "$binary" | tr ' ' '\n' | grep -qx arm64; then
  echo "$binary is $(lipo -archs "$binary"); an arm64 slice is required" >&2
  exit 1
fi

crate_version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
# CFBundleShortVersionString and CFBundleVersion must start with numeric dotted
# components; strip any prerelease suffix for Info.plist while keeping the full
# version label in NMTVersionLabel.
raw_version=${short_version_override:-${NIUMADEV_VERSION:-$crate_version}}
short_version=$(printf '%s' "$raw_version" | sed 's/^v//; s/[-+].*$//')
version_label=${version_label_override:-${NIUMADEV_VERSION:-v$crate_version}}

app="$out/NiuMaDev.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

case "$icon" in
  *.icns)
    if [ ! -f "$icon" ]; then
      echo "no icon file at $icon" >&2
      exit 1
    fi
    cp "$icon" "$app/Contents/Resources/AppIcon.icns"
    ;;
  *)
    iconset=$(mktemp -d)
    trap 'rm -rf "$iconset"' EXIT
    mkdir -p "$iconset/AppIcon.iconset"
    for spec in 16:16x16 32:16x16@2x 32:32x32 64:32x32@2x 128:128x128 256:128x128@2x 256:256x256 512:256x256@2x 512:512x512 1024:512x512@2x; do
      pixels=${spec%%:*}
      name=${spec#*:}
      sips -z "$pixels" "$pixels" "$icon" --out "$iconset/AppIcon.iconset/icon_$name.png" >/dev/null
    done
    iconutil --convert icns --output "$app/Contents/Resources/AppIcon.icns" "$iconset/AppIcon.iconset"
    ;;
esac

cp "$binary" "$app/Contents/MacOS/NiuMaDev"

framework=$(dirname "$binary")/Sparkle.framework
if [ ! -d "$framework" ]; then
  echo "no Sparkle.framework beside $binary; build first" >&2
  exit 1
fi
mkdir -p "$app/Contents/Frameworks"
# Preserve Versions/Current symlinks sealed by Sparkle's code signature.
ditto "$framework" "$app/Contents/Frameworks/Sparkle.framework"
# Unsandboxed desktop apps do not use Sparkle's XPC services.
rm -rf "$app/Contents/Frameworks/Sparkle.framework/Versions/B/XPCServices"

sed \
  -e "s|@@BUNDLE_ID@@|$identifier|g" \
  -e "s|@@SHORT_VERSION@@|$short_version|g" \
  -e "s|@@VERSION_LABEL@@|$version_label|g" \
  -e "s|@@MIN_MACOS@@|$min_macos|g" \
  assets/macos/Info.plist > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist" >/dev/null

printf 'APPL????' > "$app/Contents/PkgInfo"

codesign --force --sign "$sign" --timestamp=none "$app" >/dev/null 2>&1 ||
  codesign --force --sign "$sign" "$app"
codesign --verify --strict "$app"

echo "$app"
