# NiuMaDev PowerShell shell integration: FinalTerm OSC 133 + OSC 7 + ;K marks.
# Evaluated at session start via `-NoExit -EncodedCommand <utf16le-base64>`.
# Installs prompt and ReadLine hooks together behind a PSReadLine check so
# sessions without PSReadLine emit no partial marks.

& {
    if ($env:POWERSHELL_UPDATECHECK -eq 'Off') { return }
    $cacheDir = Join-Path $env:LOCALAPPDATA "Microsoft\PowerShell\$($PSVersionTable.GitCommitId)"
    $marker = Get-ChildItem -LiteralPath $cacheDir -Filter 'update*' -File -ErrorAction Ignore |
        Select-Object -First 1
    if (-not ($marker -and $marker.Name -match '^update(\d+)_(v[^_]+)_')) { return }

    $channel = if ($matches[1] -eq '2') { 'LTS' } else { 'stable' }
    $tag = $matches[2]
    $notice = @(
        "A new PowerShell $channel release is available: $tag"
        'Upgrade now, or check out the release page at:'
        "  https://aka.ms/PowerShell-Release?tag=$tag"
    )
    $width = ($notice | Measure-Object -Property Length -Maximum).Maximum
    $e = [char]27
    foreach ($line in $notice) {
        [Console]::WriteLine("$e[7m$($line.PadRight($width))$e[0m")
    }
    [Console]::WriteLine()
}

if (Get-Module PSReadLine) {
    $Global:__NmtOriginalPrompt = $function:prompt
    $Global:__NmtReadLineCompleted = $false
    function Global:prompt {
        # Read exit status first before any other statement resets $?.
        $success = $?
        $lastExit = $global:LASTEXITCODE
        $code = if ($success) { 0 } elseif ($lastExit -is [int] -and $lastExit -ne 0) { $lastExit } else { 1 }
        $e = [char]27
        $b = [char]7
        $osc7 = ''
        if ($pwd.Provider.Name -eq 'FileSystem') {
            $uri = try { [System.Uri]::new($pwd.ProviderPath).AbsoluteUri } catch { "file:///$($pwd.ProviderPath -replace '\\','/')" }
            $osc7 = "$e]7;$uri$b"
        }
        $clearAtBoundary = ($Global:__NmtReadLineCompleted -eq $true)
        $Global:__NmtReadLineCompleted = $false
        # Exit any stuck alternate screen after ;D and clear the boundary before ;A.
        $clear = if ($clearAtBoundary) { "$e[?1049l$e[2J$e[3J$e[H" } else { '' }
        "$osc7$e]133;D;$code$b$clear$e]133;A$b" + (& $Global:__NmtOriginalPrompt) + "$e]133;B$b"
    }

    $Global:__NmtOriginalClearHost = ${function:Clear-Host}
    function Global:Clear-Host {
        $e = [char]27
        $b = [char]7
        [Console]::Write("$e]133;K$b")
        & $Global:__NmtOriginalClearHost
    }

    $Global:__NmtOriginalReadLine = $function:PSConsoleHostReadLine
    function Global:PSConsoleHostReadLine {
        $line = & $Global:__NmtOriginalReadLine
        $Global:__NmtReadLineCompleted = $true
        $e = [char]27
        $b = [char]7
        $encoded = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([string]$line))
        if ($encoded.Length -gt 16000) {
            [Console]::Write("$e]133;C$b")
        } else {
            [Console]::Write("$e]133;C;cmdline=$encoded$b")
        }
        $line
    }

    # Prime one empty A->B->C cycle so the first real prompt's ;D grants trust immediately.
    $e = [char]27
    $b = [char]7
    [Console]::Write("$e]133;A$b$e]133;B$b$e]133;C$b")
}
