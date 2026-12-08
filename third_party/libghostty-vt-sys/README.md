# libghostty-vt-sys

Raw FFI bindings for libghostty-vt.

- Automatically links the checked-in static archive under `prebuilt/<TARGET>/`
  when available (so normal builds and CI do not need Zig or LLVM binutils).
- Set `NMT_BUILD_LIBGHOSTTY_FROM_SOURCE=1` or `NMT_USE_PREBUILT_LIBGHOSTTY=0`
  to force building `libghostty-vt` from Ghostty sources via Zig instead.
- Set `NMT_USE_PREBUILT_LIBGHOSTTY=1` to require `prebuilt/<TARGET>/` and fail
  if no prebuilt package exists for the target. The checked-in Windows package
  keeps already-localized static archives in `lib/`. The macOS package is a
  single `lib/libghostty-vt.a`, into which Zig already folds simdutf and
  highway. Regenerate the packages with `scripts/update-libghostty-prebuilt.ps1`
  (Windows) and `scripts/update-libghostty-prebuilt-macos.sh` (macOS).
- Set `LIBGHOSTTY_VT_SYS_OPTIMIZE` to `Debug`, `ReleaseSafe`, `ReleaseFast`, or
  `ReleaseSmall` to override the Zig optimize mode used by vendored builds.
- If the `pkg-config` feature is enabled, the build will use an installed
  `libghostty-vt` found through `pkg-config` only when `GHOSTTY_SOURCE_DIR` is
  unset. With the default static link mode, it probes Ghostty's
  `libghostty-vt-static` pkg-config module instead.
- libghostty-vt is pre-1.0, so these bindings do not guarantee compatibility
  with arbitrary installed C API revisions.
