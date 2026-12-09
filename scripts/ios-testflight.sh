#!/bin/sh
# Build the NiuMaDev v3 iOS app for devices and upload to TestFlight (or export .ipa).
#
#   scripts/ios-testflight.sh             archive and upload
#   scripts/ios-testflight.sh --no-upload archive and export an .ipa only
#
# Configure NMD_DEVELOPMENT_TEAM and NMD_BUNDLE_ID in mobile/ios/Config/Local.xcconfig
# or via environment variables. Optional App Store Connect API key env vars:
#   NMD_ASC_KEY_PATH, NMD_ASC_KEY_ID, NMD_ASC_ISSUER_ID
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
ios="$root/mobile/ios"

upload=1

for arg in "$@"; do
    case $arg in
        --no-upload) upload=0 ;;
        *) echo "unknown option: $arg" >&2; exit 2 ;;
    esac
done

team=${NMD_DEVELOPMENT_TEAM:-}
if [ -z "$team" ] && [ -f "$ios/Config/Local.xcconfig" ]; then
    team=$(sed -n 's/^[[:space:]]*NMD_DEVELOPMENT_TEAM[[:space:]]*=[[:space:]]*\([A-Z0-9]*\).*/\1/p' \
        "$ios/Config/Local.xcconfig")
fi
if [ -z "$team" ]; then
    echo "no team: set NMD_DEVELOPMENT_TEAM in mobile/ios/Config/Local.xcconfig" >&2
    exit 1
fi

auth=""
if [ -n "${NMD_ASC_KEY_PATH:-}" ]; then
    : "${NMD_ASC_KEY_ID:?NMD_ASC_KEY_ID is required with NMD_ASC_KEY_PATH}"
    : "${NMD_ASC_ISSUER_ID:?NMD_ASC_ISSUER_ID is required with NMD_ASC_KEY_PATH}"
    auth="-authenticationKeyPath $NMD_ASC_KEY_PATH -authenticationKeyID $NMD_ASC_KEY_ID -authenticationKeyIssuerID $NMD_ASC_ISSUER_ID"
fi

build=$(date -u +%Y%m%d%H%M)
work="$ios/build/testflight-$build"
archive="$work/NiuMaDev.xcarchive"

mkdir -p "$work"

# shellcheck disable=SC2086
xcodebuild archive \
    -project "$ios/NiuMaDev.xcodeproj" \
    -scheme NiuMaDev \
    -configuration Release \
    -destination 'generic/platform=iOS' \
    -archivePath "$archive" \
    -allowProvisioningUpdates $auth \
    CURRENT_PROJECT_VERSION="$build"

if [ "$upload" = 1 ]; then
    destination=upload
else
    destination=export
fi

cat > "$work/ExportOptions.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>method</key>
    <string>app-store-connect</string>
    <key>destination</key>
    <string>$destination</string>
    <key>teamID</key>
    <string>$team</string>
    <key>signingStyle</key>
    <string>automatic</string>
    <key>manageAppVersionAndBuildNumber</key>
    <false/>
    <key>uploadSymbols</key>
    <true/>
</dict>
</plist>
EOF

# shellcheck disable=SC2086
xcodebuild -exportArchive \
    -archivePath "$archive" \
    -exportOptionsPlist "$work/ExportOptions.plist" \
    -exportPath "$work/export" \
    -allowProvisioningUpdates $auth

if [ "$upload" = 1 ]; then
    echo "uploaded build $build to TestFlight"
else
    echo "exported build $build to $work/export"
fi
