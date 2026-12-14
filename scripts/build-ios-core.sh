#!/bin/sh
# Build the pure-Rust UniFFI core (crates/mobile) for the iOS platform and
# configuration Xcode is building, and generate Swift + C FFI bindings.
#
# Output artifacts:
#   $BUILT_PRODUCTS_DIR/libnmd_mobile.a
#   mobile/ios/NiuMaDevCore/Generated/{NiuMaDevCore.swift,NiuMaDevCoreFFI.h,module.modulemap}
set -eu

: "${PLATFORM_NAME:?run this from the NiuMaDevCore target in Xcode}"
: "${CONFIGURATION:?run this from the NiuMaDevCore target in Xcode}"
: "${BUILT_PRODUCTS_DIR:?run this from the NiuMaDevCore target in Xcode}"

root=$(cd "$(dirname "$0")/.." && pwd)
generated="$root/mobile/ios/NiuMaDevCore/Generated"

case $PLATFORM_NAME in
    iphoneos) target=aarch64-apple-ios ;;
    iphonesimulator) target=aarch64-apple-ios-sim ;;
    *) echo "error: unsupported platform $PLATFORM_NAME" >&2; exit 1 ;;
esac

case $CONFIGURATION in
    Debug) profile=dev; profile_dir=debug ;;
    *) profile=release; profile_dir=release ;;
esac

# Strip Xcode's iOS SDKROOT so proc macros and build scripts link against macOS.
in_login_shell() {
    if [ -n "${CARGO_NET_OFFLINE:-}" ]; then
        env -i HOME="$HOME" USER="${USER:-}" LOGNAME="${LOGNAME:-}" \
            TMPDIR="${TMPDIR:-/tmp}" \
            DEVELOPER_DIR="${DEVELOPER_DIR:-}" \
            CARGO_NET_OFFLINE="$CARGO_NET_OFFLINE" \
            IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-18.0}" \
            "${SHELL:-/bin/zsh}" -lc 'cd "$0" && exec "$@"' "$root" "$@"
    else
        env -i HOME="$HOME" USER="${USER:-}" LOGNAME="${LOGNAME:-}" \
            TMPDIR="${TMPDIR:-/tmp}" \
            DEVELOPER_DIR="${DEVELOPER_DIR:-}" \
            IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-18.0}" \
            "${SHELL:-/bin/zsh}" -lc 'cd "$0" && exec "$@"' "$root" "$@"
    fi
}

in_login_shell cargo build -p nmd_mobile --lib --profile "$profile" --target "$target"

library="$root/target/$target/$profile_dir/libnmd_mobile.a"

mkdir -p "$BUILT_PRODUCTS_DIR"
if ! cmp -s "$library" "$BUILT_PRODUCTS_DIR/libnmd_mobile.a"; then
    cp "$library" "$BUILT_PRODUCTS_DIR/libnmd_mobile.a"
fi

stamp="$generated/.stamp"
if [ -f "$stamp" ] && [ "$stamp" -nt "$library" ]; then
    exit 0
fi

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

in_login_shell cargo run -q -p uniffi-bindgen -- generate \
    --metadata-no-deps \
    --library "$library" \
    --language swift \
    --out-dir "$scratch"

mv "$scratch/NiuMaDevCoreFFI.modulemap" "$scratch/module.modulemap"

mkdir -p "$generated"
for file in NiuMaDevCore.swift NiuMaDevCoreFFI.h module.modulemap; do
    if ! cmp -s "$scratch/$file" "$generated/$file"; then
        cp "$scratch/$file" "$generated/$file"
    fi
done
touch "$stamp"
