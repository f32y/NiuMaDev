# libghostty-vt-sys

Raw FFI bindings for libghostty-vt.

- By default, builds `libghostty-vt` from the pinned Ghostty sources via Zig
  (requires Zig `0.17.0`+ on `PATH`, currently tested with `0.17.1`).
- Set `NMT_USE_PREBUILT_LIBGHOSTTY=1` to link the checked-in static archive
  under `prebuilt/<TARGET>/` instead (fails if no prebuilt package exists for
  the target). Both the Windows (`lib/ghostty-vt-static.lib`) and macOS
  (`lib/libghostty-vt.a`) packages are single self-contained archives into which
  Zig already folds simdutf and highway. Regenerate the packages with
  `scripts/update-libghostty-prebuilt.ps1` (Windows) and
  `scripts/update-libghostty-prebuilt-macos.sh` (macOS).
- Set `NMT_BUILD_LIBGHOSTTY_FROM_SOURCE=1` to force building `libghostty-vt`
  from Ghostty sources via Zig even when `NMT_USE_PREBUILT_LIBGHOSTTY=1` or the
  `pkg-config` feature is set.
- Set `LIBGHOSTTY_VT_SYS_OPTIMIZE` to `Debug`, `ReleaseSafe`, `ReleaseFast`, or
  `ReleaseSmall` to override the Zig optimize mode used by vendored builds.
- If the `pkg-config` feature is enabled, the build will use an installed
  `libghostty-vt` found through `pkg-config` only when `GHOSTTY_SOURCE_DIR` is
  unset. With the default static link mode, it probes Ghostty's
  `libghostty-vt-static` pkg-config module instead.
- These bindings track `libghostty-vt` `1.1.0` plus local BlockSet and Kitty
  extensions, so arbitrary system-installed revisions may not match every symbol.
