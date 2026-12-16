# NiuMaDev iOS Companion (v3)

Native SwiftUI companion app for NiuMaDev v3 supporting iPhone and iPad (iOS 18.0+, with iOS 26 Liquid Glass styling).

## Prerequisites

- Xcode 26+ / 27+
- [XcodeGen](https://github.com/yonaskolb/XcodeGen) (`brew install xcodegen`)
- Rust targets:
  ```sh
  rustup target add aarch64-apple-ios aarch64-apple-ios-sim
  ```

## Generate & Build

```sh
cd mobile/ios
xcodegen generate
open NiuMaDev.xcodeproj
```

Or build from the command line for Simulator:

```sh
xcodebuild \
  -project mobile/ios/NiuMaDev.xcodeproj \
  -scheme NiuMaDev \
  -destination 'generic/platform=iOS Simulator' \
  CODE_SIGNING_ALLOWED=NO \
  build
```

## Device Signing & TestFlight

Copy `Config/Local.xcconfig.example` to `Config/Local.xcconfig` (gitignored) and set `NMD_DEVELOPMENT_TEAM`, `NMD_BUNDLE_ID`, and optional `NMD_PUSH_ENDPOINT`. Then run:

```sh
python3 scripts/ios-testflight.py            # archive & upload to TestFlight
python3 scripts/ios-testflight.py --no-upload # archive & export .ipa locally
```

## Pairing

Open **Settings -> Remote** on desktop NiuMaDev v3, click **Pair a device**, and scan the QR code or open the `nmd://pair?v=3&...` URI on iOS.
