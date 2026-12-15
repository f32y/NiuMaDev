<#
.SYNOPSIS
    Retries a PowerShell scriptblock on failure with a fixed delay.
.DESCRIPTION
    Executes -Action up to (1 + MaxRetries) times, sleeping DelaySeconds between
    failed attempts and emitting GitHub Actions warning/error annotations.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [scriptblock]$Action,
    [int]$MaxRetries = 3,
    [int]$DelaySeconds = 5,
    [string]$Label = "command"
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$retry = 0

while ($true) {
    $succeeded = $false
    $exitCode = 1
    $errorMessage = ""

    try {
        $global:LASTEXITCODE = 0
        & $Action
        if ($null -eq $LASTEXITCODE -or $LASTEXITCODE -eq 0) {
            $succeeded = $true
        } else {
            $exitCode = $LASTEXITCODE
        }
    }
    catch {
        $errorMessage = $_.Exception.Message
        if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {
            $exitCode = $LASTEXITCODE
        }
    }

    if ($succeeded) {
        return
    }

    $detail = if ($errorMessage) { "exit ${exitCode}: $errorMessage" } else { "exit ${exitCode}" }

    if ($retry -ge $MaxRetries) {
        Write-Host "::error::Command '$Label' failed after $($retry + 1) attempts ($detail)"
        throw "Command '$Label' failed after $($retry + 1) attempts ($detail)"
    }

    $retry++
    Write-Host "::warning::Command '$Label' failed ($detail); retrying in ${DelaySeconds}s (retry $retry/$MaxRetries)"
    Start-Sleep -Seconds $DelaySeconds
}
