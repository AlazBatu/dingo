#Requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Build Dingo CLI in release mode and install atomically into %USERPROFILE%\.cargo\bin\dingo.exe
# (or $env:DINGO_INSTALL_BIN if set).

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$dest = if ($env:DINGO_INSTALL_BIN) {
    $env:DINGO_INSTALL_BIN
} else {
    Join-Path (Join-Path (Join-Path $env:USERPROFILE '.cargo') 'bin') 'dingo.exe'
}
$destDir = Split-Path -Parent $dest

Push-Location $repoRoot
try {
    & cargo build --release -p dingo-cli
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
} finally {
    Pop-Location
}

$built = Join-Path (Join-Path (Join-Path $repoRoot 'target') 'release') 'dingo.exe'
if (-not (Test-Path -LiteralPath $built -PathType Leaf)) {
    throw "Built binary not found: $built"
}

if (-not (Test-Path -LiteralPath $destDir)) {
    New-Item -ItemType Directory -Path $destDir -Force | Out-Null
}

$tmp = Join-Path $destDir (".dingo.new.{0}.exe" -f [System.Guid]::NewGuid().ToString('N'))
try {
    Copy-Item -LiteralPath $built -Destination $tmp -Force
    Move-Item -LiteralPath $tmp -Destination $dest -Force
} finally {
    if (Test-Path -LiteralPath $tmp) {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}

& $dest --version
if ($LASTEXITCODE -ne 0) {
    throw "Installed dingo binary failed --version check (exit $LASTEXITCODE)"
}

$pathEntries = ($env:Path -split ';') | ForEach-Object { $_.TrimEnd('\') }
if ($pathEntries -notcontains $destDir.TrimEnd('\')) {
    Write-Host ""
    Write-Host "Note: $destDir is not on your PATH yet. Add it or restart your terminal." -ForegroundColor Yellow
}
