#Requires -Version 5.1
param([switch]$App, [switch]$Undo, [switch]$Help)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Help) {
    Write-Host @'
Usage: .\scripts\install-local.ps1 [-App | -Undo | -Help]
  (no option)  Build and install the dingo CLI into %USERPROFILE%\.cargo\bin.
  -App         Build and install the desktop app, keeping the previous installer.
  -Undo        Run the previous installer, or install the previous released version,
               which also brings its command line tool.
  -Help        Show this help.
'@
    exit 0
}
if ($App -and $Undo) { throw 'Choose either -App or -Undo, not both.' }

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$installDir = Join-Path $env:LOCALAPPDATA 'Dingo'
$keepDir = Join-Path $env:LOCALAPPDATA 'DingoLocalBuild'
$appExe = Join-Path $installDir 'dingo-desktop.exe'
$currentExe = Join-Path $keepDir 'current.exe'
$previousExe = Join-Path $keepDir 'previous.exe'
$previousTxt = Join-Path $keepDir 'previous.txt'
$uninstallKey = if ($env:DINGO_UNINSTALL_KEY) { $env:DINGO_UNINSTALL_KEY } else { 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Dingo' }

function Get-InstalledVersion {
    if (-not (Test-Path -LiteralPath $uninstallKey -ErrorAction SilentlyContinue)) { return $null }
    $props = Get-ItemProperty -LiteralPath $uninstallKey -Name DisplayVersion -ErrorAction SilentlyContinue
    if ($props -and $props.DisplayVersion) { return [string]$props.DisplayVersion }
    return $null
}

function Assert-DingoNotRunning {
    $running = @(Get-Process -Name 'dingo', 'dingo-desktop' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and (Split-Path -Parent $_.Path) -eq $installDir })
    if ($running.Count -gt 0) {
        throw "Dingo is open (process $($running.Id -join ', ')). Quit it and run this command again."
    }
}

# Runs an installer without windows. True when it went well and the app is there.
function Invoke-Setup([string]$Path) {
    $proc = Start-Process -FilePath $Path -ArgumentList '/S' -Wait -PassThru
    return $proc.ExitCode -eq 0 -and (Test-Path -LiteralPath $appExe -PathType Leaf)
}

function Assert-FreeSpace {
    $driveRoot = [IO.Path]::GetPathRoot((Resolve-Path -LiteralPath (Join-Path $repoRoot 'desktop')).Path)
    $freeBytes = (New-Object IO.DriveInfo $driveRoot).AvailableFreeSpace
    if ($freeBytes -lt 1GB) {
        throw "Only $([math]::Floor($freeBytes / 1MB)) MB free at $driveRoot; at least 1024 MB (1 GB) is needed to build."
    }
}

function Ensure-TauriCli {
    $hasTauri = $false
    try { & cargo tauri --version *> $null; if ($LASTEXITCODE -eq 0) { $hasTauri = $true } } catch {}
    if (-not $hasTauri) {
        Write-Host 'cargo tauri not found; installing it with scripts/ci/install_tauri_cli.py...'
        $py = if (Get-Command python -ErrorAction SilentlyContinue) { 'python' } else { 'python3' }
        & $py ([IO.Path]::Combine($repoRoot, 'scripts', 'ci', 'install_tauri_cli.py'))
        if ($LASTEXITCODE -ne 0) { throw "install_tauri_cli.py failed with exit code $LASTEXITCODE" }
    }
}

function Install-Cli {
    $dest = if ($env:DINGO_INSTALL_BIN) { $env:DINGO_INSTALL_BIN } else { [IO.Path]::Combine($env:USERPROFILE, '.cargo', 'bin', 'dingo.exe') }
    $destDir = Split-Path -Parent $dest
    Push-Location $repoRoot
    try {
        & cargo build --release -p dingo-cli
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
    } finally { Pop-Location }

    $built = [IO.Path]::Combine($repoRoot, 'target', 'release', 'dingo.exe')
    if (-not (Test-Path -LiteralPath $built -PathType Leaf)) { throw "Built binary not found: $built" }
    if (-not (Test-Path -LiteralPath $destDir)) { New-Item -ItemType Directory -Path $destDir -Force | Out-Null }

    $tmp = Join-Path $destDir (".dingo.new.{0}.exe" -f [Guid]::NewGuid().ToString('N'))
    try {
        Copy-Item -LiteralPath $built -Destination $tmp -Force
        Move-Item -LiteralPath $tmp -Destination $dest -Force
    } finally {
        if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
    }
    & $dest --version
    if ($LASTEXITCODE -ne 0) { throw "Installed dingo binary failed --version check (exit $LASTEXITCODE)" }

    $pathEntries = ($env:Path -split ';') | ForEach-Object { $_.TrimEnd('\') }
    if ($pathEntries -notcontains $destDir.TrimEnd('\')) {
        Write-Host "`nNote: $destDir is not on your PATH yet. Add it or restart your terminal." -ForegroundColor Yellow
    }
}

function Install-App {
    Assert-DingoNotRunning
    Assert-FreeSpace
    Ensure-TauriCli

    $bundleDir = [IO.Path]::Combine($repoRoot, 'desktop', 'target', 'release', 'bundle', 'nsis')
    if (Test-Path -LiteralPath $bundleDir) { Remove-Item -LiteralPath $bundleDir -Recurse -Force }
    Push-Location (Join-Path $repoRoot 'desktop')
    try {
        & cargo tauri build --bundles nsis
        if ($LASTEXITCODE -ne 0) { throw "cargo tauri build failed with exit code $LASTEXITCODE" }
    } finally { Pop-Location }

    $exes = @(Get-ChildItem -LiteralPath $bundleDir -Filter '*.exe' -File -ErrorAction SilentlyContinue)
    if ($exes.Count -ne 1) { throw "Expected 1 installer .exe in $bundleDir, found $($exes.Count)." }
    $installer = $exes[0].FullName
    $priorVersion = Get-InstalledVersion

    if (-not (Invoke-Setup $installer)) {
        $hint = if (Test-Path -LiteralPath $currentExe -PathType Leaf) {
            "To restore the previous app, run: & `"$currentExe`" /S"
        } elseif ($priorVersion) {
            $webPs1 = [IO.Path]::Combine($repoRoot, 'website', 'install.ps1')
            "To restore version $priorVersion, run: `$env:DINGO_VERSION='$priorVersion'; & `"$webPs1`""
        } else { 'No previous local build is saved.' }
        throw "The installer failed, or $appExe is missing. $hint"
    }

    if (-not (Test-Path -LiteralPath $keepDir)) { New-Item -ItemType Directory -Path $keepDir -Force | Out-Null }
    $tmpCurrent = Join-Path $keepDir 'current.new.exe'
    $tmpPrevTxt = Join-Path $keepDir 'previous.txt.new'
    try {
        Copy-Item -LiteralPath $installer -Destination $tmpCurrent -Force
        if (Test-Path -LiteralPath $currentExe -PathType Leaf) {
            Move-Item -LiteralPath $currentExe -Destination $previousExe -Force
            try { Move-Item -LiteralPath $tmpCurrent -Destination $currentExe -Force }
            catch { Move-Item -LiteralPath $previousExe -Destination $currentExe -Force; throw }
            Remove-Item -LiteralPath $previousTxt -Force -ErrorAction SilentlyContinue
        } elseif ($priorVersion) {
            [IO.File]::WriteAllText($tmpPrevTxt, $priorVersion)
            Move-Item -LiteralPath $tmpCurrent -Destination $currentExe -Force
            Move-Item -LiteralPath $tmpPrevTxt -Destination $previousTxt -Force
            Remove-Item -LiteralPath $previousExe -Force -ErrorAction SilentlyContinue
        } else { Move-Item -LiteralPath $tmpCurrent -Destination $currentExe -Force }
    } finally {
        Remove-Item -LiteralPath $tmpCurrent, $tmpPrevTxt -Force -ErrorAction SilentlyContinue
    }

    Write-Host "Installed $appExe"
    if ((Test-Path -LiteralPath $previousExe) -or (Test-Path -LiteralPath $previousTxt)) {
        Write-Host 'To undo: .\scripts\install-local.ps1 -Undo'
    }
    Write-Host 'Open Dingo to use the new version.'
}

function Undo-App {
    Assert-DingoNotRunning
    if (Test-Path -LiteralPath $previousExe -PathType Leaf) {
        if (-not (Invoke-Setup $previousExe)) { throw "The installer of the previous app failed, or $appExe is missing: $previousExe" }
        $swapExe = Join-Path $keepDir 'swap.exe'
        if (Test-Path -LiteralPath $currentExe -PathType Leaf) {
            Move-Item -LiteralPath $currentExe -Destination $swapExe -Force
            try { Move-Item -LiteralPath $previousExe -Destination $currentExe -Force }
            catch { Move-Item -LiteralPath $swapExe -Destination $currentExe -Force; throw }
            try { Move-Item -LiteralPath $swapExe -Destination $previousExe -Force }
            catch {
                Move-Item -LiteralPath $currentExe -Destination $previousExe -Force
                Move-Item -LiteralPath $swapExe -Destination $currentExe -Force
                throw
            }
        } else { Move-Item -LiteralPath $previousExe -Destination $currentExe -Force }
        Write-Host 'Restored the previous desktop app.'
        if (Test-Path -LiteralPath $previousExe) { Write-Host 'Run -Undo again to switch back.' }
    } elseif (Test-Path -LiteralPath $previousTxt -PathType Leaf) {
        $ver = (Get-Content -LiteralPath $previousTxt -Raw).Trim()
        if (-not $ver) { throw 'Nothing to undo.' }
        $saved = @{ DINGO_VERSION = $env:DINGO_VERSION; DINGO_CLI_ONLY = $env:DINGO_CLI_ONLY; DINGO_ZIP_URL = $env:DINGO_ZIP_URL }
        $env:DINGO_VERSION = $ver
        Remove-Item Env:DINGO_CLI_ONLY, Env:DINGO_ZIP_URL -ErrorAction SilentlyContinue
        $global:LASTEXITCODE = 0
        try {
            & ([IO.Path]::Combine($repoRoot, 'website', 'install.ps1'))
            if ($LASTEXITCODE -ne 0) { throw "website\install.ps1 failed with exit code $LASTEXITCODE." }
        } finally {
            foreach ($k in $saved.Keys) {
                if ($null -eq $saved[$k]) { Remove-Item "Env:$k" -ErrorAction SilentlyContinue }
                else { Set-Item "Env:$k" -Value $saved[$k] }
            }
        }
        if (-not (Test-Path -LiteralPath $appExe -PathType Leaf)) { throw "$appExe is missing after website\install.ps1." }
        if (Test-Path -LiteralPath $currentExe -PathType Leaf) { Move-Item -LiteralPath $currentExe -Destination $previousExe -Force }
        Remove-Item -LiteralPath $previousTxt -Force -ErrorAction SilentlyContinue
        Write-Host "Restored released version $ver. Run -Undo again for your own build."
    } else { throw 'Nothing to undo.' }
}

if ($App) { Install-App } elseif ($Undo) { Undo-App } else { Install-Cli }
