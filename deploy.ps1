[CmdletBinding()]
param(
    [switch]$Build
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = $PSScriptRoot
if ([string]::IsNullOrWhiteSpace($repoRoot)) {
    $repoRoot = (Get-Location).Path
}

if ($Build) {
    Push-Location -LiteralPath $repoRoot
    try {
        & cargo build --workspace --release --offline
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
    } finally {
        Pop-Location
    }
}

$srcExe = Join-Path $repoRoot 'target\release\slate-app.exe'
if (-not (Test-Path -LiteralPath $srcExe)) {
    Write-Error "Release binary not found at '$srcExe'. Run with -Build first."
    exit 1
}

$destDir = Join-Path $env:LOCALAPPDATA 'SlateHUD'
$destExe = Join-Path $destDir 'SlateHUD.exe'
$targetNames = @('SlateHUD', 'slate-app')

# Gracefully close any running SlateHUD instances first.
$running = @(Get-Process -Name $targetNames -ErrorAction SilentlyContinue)
$sentClose = $false
foreach ($proc in $running) {
    try {
        if ($proc.MainWindowHandle -ne [IntPtr]::Zero) {
            [void]$proc.CloseMainWindow()
            $sentClose = $true
        }
    } catch {
        # Process may have exited concurrently.
    }
}

if ($running.Count -gt 0 -and -not $sentClose) {
    foreach ($proc in $running) {
        Stop-Process -Id $proc.Id -ErrorAction SilentlyContinue
    }
}

# Wait up to 3 seconds for processes to exit and target binary to unlock.
$startUtc = [DateTime]::UtcNow
$deadlineUtc = $startUtc.AddSeconds(3)
$forceSent = ($running.Count -gt 0 -and -not $sentClose)
$unlocked = $false

while ([DateTime]::UtcNow -lt $deadlineUtc) {
    $alive = @(Get-Process -Name $targetNames -ErrorAction SilentlyContinue)
    if ($alive.Count -gt 0 -and -not $forceSent -and ([DateTime]::UtcNow -ge $startUtc.AddSeconds(1))) {
        foreach ($proc in $alive) {
            Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
        }
        $forceSent = $true
    }

    $fileLocked = $false
    if (Test-Path -LiteralPath $destExe) {
        try {
            $stream = [System.IO.File]::Open(
                $destExe,
                [System.IO.FileMode]::Open,
                [System.IO.FileAccess]::ReadWrite,
                [System.IO.FileShare]::None
            )
            $stream.Dispose()
        } catch [System.IO.IOException] {
            $fileLocked = $true
        } catch [System.UnauthorizedAccessException] {
            $fileLocked = $true
        }
    }

    if ($alive.Count -eq 0 -and -not $fileLocked) {
        $unlocked = $true
        break
    }

    Start-Sleep -Milliseconds 150
}

if (-not $unlocked) {
    Write-Error "Timed out waiting for '$destExe' to unlock after 3 seconds."
    exit 1
}

if (-not (Test-Path -LiteralPath $destDir)) {
    New-Item -ItemType Directory -Path $destDir -Force | Out-Null
}

Copy-Item -LiteralPath $srcExe -Destination $destExe -Force
Start-Process -FilePath $destExe -WorkingDirectory $destDir | Out-Null

$version = (Get-Item -LiteralPath $destExe).VersionInfo.ProductVersion
if ([string]::IsNullOrWhiteSpace($version)) {
    $cargoToml = Join-Path $repoRoot 'Cargo.toml'
    if (Test-Path -LiteralPath $cargoToml) {
        $match = Select-String -LiteralPath $cargoToml -Pattern '^\s*version\s*=\s*"([^"]+)"' | Select-Object -First 1
        if ($match) {
            $version = $match.Matches[0].Groups[1].Value
        }
    }
}
if ([string]::IsNullOrWhiteSpace($version)) {
    $version = 'dev'
}

$timestamp = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
Write-Output "Deployed SlateHUD v$version at $timestamp -> $destExe"
