$ErrorActionPreference = "Stop"

$RootDir = Split-Path -Parent $PSScriptRoot
$OutDir = Join-Path $RootDir "web\src\wasm"

cargo build `
  --manifest-path (Join-Path $RootDir "Cargo.toml") `
  -p nmd_web_core `
  --target wasm32-unknown-unknown `
  --profile wasm-release

if (-not (Test-Path $OutDir)) {
  New-Item -ItemType Directory -Path $OutDir | Out-Null
}
Get-ChildItem -Path $OutDir -Filter "nmd_web_core*" -ErrorAction SilentlyContinue | Remove-Item -Force

wasm-bindgen `
  --target web `
  --remove-name-section `
  --remove-producers-section `
  --out-dir $OutDir `
  --out-name nmd_web_core `
  (Join-Path $RootDir "target\wasm32-unknown-unknown\wasm-release\nmd_web_core.wasm")

if (Get-Command wasm-opt -ErrorAction SilentlyContinue) {
  wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int `
    (Join-Path $OutDir "nmd_web_core_bg.wasm") `
    -o (Join-Path $OutDir "nmd_web_core_bg.wasm")
}

Get-Item (Join-Path $OutDir "nmd_web_core_bg.wasm") | Select-Object Name, Length
