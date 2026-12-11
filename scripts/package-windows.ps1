<#
.SYNOPSIS
    Packages NiuMaDev for Windows as a portable .zip archive with SHA-256 and JSON metadata.
.DESCRIPTION
    Builds NiuMaDev.exe (unless -SkipBuild is provided), compresses a flat zip archive
    ready for both direct download and in-place self-updates, writes a sha256sum-compatible
    .sha256 sidecar, and writes a .meta.json file consumed by the release feed publisher.
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$Tag = "",
    [string]$Profile = "release",
    [string]$Arch = "x86_64",
    [string]$Binary = "",
    [string]$OutDir = "dist",
    [switch]$SkipBuild,
    [switch]$Locked
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $repoRoot

try {
    $cargoToml = Get-Content (Join-Path $repoRoot "Cargo.toml") -Raw
    $crateVersionMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $crateVersionMatch.Success) {
        throw "Could not read workspace version from Cargo.toml"
    }
    $crateVersion = $crateVersionMatch.Groups[1].Value

    if ([string]::IsNullOrWhiteSpace($Version)) {
        $Version = $crateVersion
    }
    $cleanVersion = $Version.Trim().TrimStart('v')

    if ([string]::IsNullOrWhiteSpace($Tag)) {
        $Tag = "v$cleanVersion"
    }

    if (-not $SkipBuild) {
        $env:NIUMADEV_VERSION = $cleanVersion
        $profileArgs = @()
        if ($Profile -eq "release") {
            $profileArgs += "--release"
        } elseif ($Profile -ne "debug") {
            $profileArgs += @("--profile", $Profile)
        }
        if ($Locked) {
            $profileArgs += "--locked"
        }

        foreach ($targetArgs in @(
            @("build", "-p", "nmd_app", "--bin", "NiuMaDev"),
            @("build", "-p", "nmd_shell_extension", "--lib")
        )) {
            $cargoArgs = $targetArgs + $profileArgs
            Write-Host "Running: cargo $($cargoArgs -join ' ')"
            & cargo @cargoArgs
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build failed with exit code $LASTEXITCODE"
            }
        }
    }

    if ([string]::IsNullOrWhiteSpace($Binary)) {
        $Binary = Join-Path $repoRoot "target/$Profile/NiuMaDev.exe"
    }
    if (-not (Test-Path $Binary -PathType Leaf)) {
        throw "Executable not found at $Binary"
    }

    $packageName = "NiuMaDev-windows-$Arch-$Tag"
    $outPath = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $repoRoot $OutDir }
    $stageDir = Join-Path $outPath $packageName
    $zipPath = Join-Path $outPath "$packageName.zip"
    $shaPath = "$zipPath.sha256"
    $metaPath = Join-Path $outPath "$packageName.meta.json"

    New-Item -ItemType Directory -Force -Path $outPath | Out-Null
    if (Test-Path $stageDir) {
        Remove-Item -Recurse -Force $stageDir
    }
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

    Copy-Item -Path $Binary -Destination (Join-Path $stageDir "NiuMaDev.exe")

    $shellExtName = "NmdShellExt.dll"
    $builtShellExt = Join-Path (Split-Path -Parent $Binary) $shellExtName
    $profileShellExt = Join-Path $repoRoot "target/$Profile/$shellExtName"
    $sourceShellExt = if (Test-Path $builtShellExt -PathType Leaf) { $builtShellExt } else { $profileShellExt }
    if (-not (Test-Path $sourceShellExt -PathType Leaf)) {
        throw "Required Windows shell extension DLL not found: $shellExtName"
    }
    Copy-Item -Path $sourceShellExt -Destination (Join-Path $stageDir $shellExtName)

    foreach ($runtimeAsset in @("conpty.dll", "OpenConsole.exe")) {
        $builtAsset = Join-Path (Split-Path -Parent $Binary) $runtimeAsset
        $repoAsset = Join-Path $repoRoot "assets/windows/$runtimeAsset"
        $sourceAsset = if (Test-Path $builtAsset -PathType Leaf) { $builtAsset } else { $repoAsset }
        if (-not (Test-Path $sourceAsset -PathType Leaf)) {
            throw "Required Windows ConPTY runtime asset not found: $runtimeAsset"
        }
        Copy-Item -Path $sourceAsset -Destination (Join-Path $stageDir $runtimeAsset)
    }

    if (Test-Path $zipPath) {
        Remove-Item -Force $zipPath
    }
    Compress-Archive -Path (Join-Path $stageDir "*") -DestinationPath $zipPath -CompressionLevel Optimal

    $digest = (Get-FileHash -Path $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $size = (Get-Item -Path $zipPath).Length

    # Write LF line endings so `sha256sum -c` on Linux runners parses the filename cleanly.
    $shaLine = "$digest  $packageName.zip`n"
    [System.IO.File]::WriteAllText($shaPath, $shaLine, [System.Text.Encoding]::ASCII)

    $meta = [ordered]@{
        target  = "windows-$Arch"
        version = $cleanVersion
        tag     = $Tag
        asset   = "$packageName.zip"
        sha256  = $digest
        size    = [int64]$size
    } | ConvertTo-Json -Depth 4
    [System.IO.File]::WriteAllText($metaPath, "$meta`n", [System.Text.UTF8Encoding]::new($false))

    Remove-Item -Recurse -Force $stageDir

    Write-Host "Packaged: $zipPath ($size bytes, sha256=$digest)"
}
finally {
    Pop-Location
}
