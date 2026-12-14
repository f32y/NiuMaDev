#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${ROOT_DIR}/web/src/wasm"

cargo build \
  --manifest-path "${ROOT_DIR}/Cargo.toml" \
  -p nmd_web_core \
  --target wasm32-unknown-unknown \
  --profile wasm-release

mkdir -p "${OUT_DIR}"
rm -f "${OUT_DIR}"/nmd_web_core*

wasm-bindgen \
  --target web \
  --remove-name-section \
  --remove-producers-section \
  --out-dir "${OUT_DIR}" \
  --out-name nmd_web_core \
  "${ROOT_DIR}/target/wasm32-unknown-unknown/wasm-release/nmd_web_core.wasm"

if command -v wasm-opt >/dev/null 2>&1; then
  wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int \
    "${OUT_DIR}/nmd_web_core_bg.wasm" \
    -o "${OUT_DIR}/nmd_web_core_bg.wasm"
fi

ls -lh "${OUT_DIR}/nmd_web_core_bg.wasm"
