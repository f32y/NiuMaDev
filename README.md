<p align="center">
  <img src="assets/app-icon.png" alt="NiuMaDev app icon" width="128" height="128">
</p>

<h1 align="center">NiuMaDev</h1>

<p align="center">A native, GPU-accelerated multi-agent desktop workbench and terminal.</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue" alt="License: MIT"></a>
  <a href="#windows"><img src="https://img.shields.io/badge/platform-Windows-0078D4" alt="Platform: Windows"></a>
  <a href="#macos"><img src="https://img.shields.io/badge/platform-macOS%20Apple%20silicon-333333?logo=apple&amp;logoColor=white" alt="Platform: macOS Apple silicon"></a>
  <a href="mobile/ios/README.md"><img src="https://img.shields.io/badge/companion-iOS-000000?logo=apple&amp;logoColor=white" alt="Companion: iOS"></a>
  <a href="web/README.md"><img src="https://img.shields.io/badge/remote-Web%20PWA-F38020?logo=cloudflare&amp;logoColor=white" alt="Remote: Web PWA"></a>
</p>

## Features

- **100% Native Desktop UI**: No Electron, no WebView. Built in Rust with a GPU-accelerated UI powered by [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui).
- **Multi-Agent Workbench**:
  - Built-in integrations for **Antigravity**, **Claude Code**, **Codex**, and **DeepSeek Harness (DSH)**.
  - **Agent Client Protocol (ACP)** support with presets for **Gemini CLI**, **OpenCode**, **Cursor**, **GitHub Copilot**, **Kiro**, **Goose**, **Amp**, **Cline**, **Roo Code**, **Windsurf**, and custom ACP agents.
- **High-Performance Embedded Terminal**: Powered by [libghostty-vt](https://github.com/ghostty-org/ghostty), supporting multi-tab workspace terminals.
- **End-to-End Encrypted Remote Control**: Access your desktop sessions on [iOS app](mobile/ios/README.md) or on web (https://nmd.f32.io).

## Build

Windows (`x86_64`) and macOS (Apple silicon, macOS 13.0+) are supported.

### libghostty-vt

`libghostty-vt` is written in Zig, and most machines do not have a Zig toolchain installed.
This repository includes prebuilt static archives for Windows (`x86_64-pc-windows-msvc`) and macOS (`aarch64-apple-darwin`) under `third_party/libghostty-vt-sys/prebuilt/`.

- By default, `libghostty-vt-sys` **automatically links the checked-in prebuilt archive** when available, so normal builds do not require Zig and debug builds still get an optimized VT parser.
- Set `NMT_USE_PREBUILT_LIBGHOSTTY=1` to strictly require the prebuilt package and fail if none exists for the target.
- Set `NMT_BUILD_LIBGHOSTTY_FROM_SOURCE=1` (or `NMT_USE_PREBUILT_LIBGHOSTTY=0`) to build `libghostty-vt` from Ghostty sources instead. This requires the Zig version specified by the pinned Ghostty checkout on your `PATH`.

After updating the pinned Ghostty commit or its patches, regenerate the prebuilt archives with `scripts/update-libghostty-prebuilt.ps1` on Windows and `scripts/update-libghostty-prebuilt-macos.sh` on macOS.

### Windows

```powershell
# PowerShell

cargo run --bin NiuMaDev
```

To build a portable release archive:

```powershell
pwsh -File scripts/package-windows.ps1 -Locked
```

To build `libghostty-vt` from source on your machine, install the required Zig toolchain (https://ziglang.org/download/), add `zig` to `PATH`, and run:

```powershell
$env:NMT_BUILD_LIBGHOSTTY_FROM_SOURCE="1"
cargo run --bin NiuMaDev
```

### macOS

Use an Apple silicon Mac with full Xcode and its **Metal Toolchain** installed. Select the full Xcode installation as the active developer directory, and in Xcode open **Settings → Components** to install **Metal Toolchain** if it is missing. On first build, `crates/updater` downloads and verifies the pinned `Sparkle.framework` automatically (or set `NMT_SPARKLE_FRAMEWORK_DIR` to reuse a local copy).

Build from the repository root, then assemble the application bundle so macOS can display the app icon, load `Sparkle.framework`, and provide application services:

```sh
cargo build --locked -p nmd_app --bin NiuMaDev
scripts/bundle-macos.sh --profile debug --out target/macos
open target/macos/NiuMaDev.app
```

The bundle includes the icon at standard and Retina resolutions and is ad-hoc signed for local use. For an optimized release build:

```sh
cargo build --locked --release -p nmd_app --bin NiuMaDev
scripts/bundle-macos.sh --profile release --out dist
```

If you set `CARGO_TARGET_DIR`, pass the resulting executable path with `--binary`.

### Web Remote PWA & iOS Companion

- **Web Remote PWA**: See [web/README.md](web/README.md) for WASM core build, local dev server, and Cloudflare deployment instructions.
- **iOS Companion**: See [mobile/ios/README.md](mobile/ios/README.md) for XcodeGen, Simulator builds, and TestFlight instructions.

## Development

Install [pre-commit](https://pre-commit.com/) hooks before committing:

```sh
pre-commit install
```

This configures the `pre-commit`, `commit-msg`, and `pre-push` hooks defined in `.pre-commit-config.yaml` (formatting, Clippy, readability, sensitive-info checks, and commit message validation).

## License

Licensed under the [MIT License](LICENSE).

App icon is created by [@KujouAika](https://github.com/KujouAika).
