<p align="center">
  <img src="assets/app-icon.png" alt="NiuMaDev app icon" width="128" height="128">
</p>

<h1 align="center">NiuMaDev</h1>

<p align="center">A native, GPU-accelerated multi-agent desktop workbench and terminal.</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MITNC--1.0-red" alt="License: MITNC-1.0"></a>
  <a href="#windows"><img src="https://img.shields.io/badge/platform-Windows-0078D4" alt="Platform: Windows"></a>
  <a href="#macos"><img src="https://img.shields.io/badge/platform-macOS%20Apple%20silicon-333333?logo=apple&amp;logoColor=white" alt="Platform: macOS Apple silicon"></a>
  <a href="mobile/ios/README.md"><img src="https://img.shields.io/badge/companion-iOS-000000?logo=apple&amp;logoColor=white" alt="Companion: iOS"></a>
  <a href="web/README.md"><img src="https://img.shields.io/badge/remote-Web%20PWA-F38020?logo=cloudflare&amp;logoColor=white" alt="Remote: Web PWA"></a>
</p>

## Features

- 100% Native Desktop UI: No Electron, no WebView. Built in Rust with a GPU-accelerated UI powered by [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui).
- Multi-Agent Workbench:
  - Built-in integrations for Antigravity, Claude Code, Codex, and DeepSeek Harness (DSH).
  - Agent Client Protocol (ACP) support with presets for any custom ACP agents.
- High-Performance Embedded Terminal: Powered by [libghostty-vt](https://github.com/ghostty-org/ghostty), supporting multi-tab workspace terminals.
- End-to-End Encrypted Remote Control: Access your desktop sessions on [iOS app](mobile/ios/README.md) or on web (https://nmd.f32.io).

## Build

Windows (`x86_64`) and macOS (Apple silicon, macOS 13.0+) are supported.

### Prerequisites

- [rustup](https://rustup.rs/)
- [zig 0.17](https://ziglang.org/download/)

By default libghostty-vt will be built in your environment. If you prefer a prebuilt libarary, set `NMD_USE_PREBUILT_LIBGHOSTTY=1` when build.

### Windows

Ensure `zig` is on `PATH`, then build and run:

```powershell
# PowerShell
cargo run --bin NiuMaDev
```

To build a portable release archive (automatically stamps the release version when `HEAD` has a `vx.y.z` tag, or builds a dev build otherwise; pass `--build-only` to skip zipping):

```powershell
python scripts/package-windows.py --locked
```

To skip installing Zig and link the checked-in prebuilt `libghostty-vt` archive instead:

```powershell
$env:NMD_USE_PREBUILT_LIBGHOSTTY="1"
cargo run --bin NiuMaDev
```

### macOS

```sh
python3 scripts/package-macos.py --profile debug --out-dir target/macos --locked
open target/macos/NiuMaDev.app
```

The bundle includes the icon at standard and Retina resolutions and is ad-hoc signed for local use. For an optimized release build (automatically stamps the release version when `HEAD` has a `vx.y.z` tag, or builds a dev build otherwise; pass `--build-only` to skip assembling `.app`):

```sh
python3 scripts/package-macos.py --profile release --out-dir dist --locked
```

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

Licensed under the [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE).

App icon is created by [@KujouAika](https://github.com/KujouAika).
