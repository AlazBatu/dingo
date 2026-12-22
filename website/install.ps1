#Requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Dingo CLI installer for Windows (x64 / arm64).
# Downloads the release zip from GitHub Releases and installs dingo.exe cleanly.

$BaseUrl = if ($env:DINGO_BASE_URL) { $env:DINGO_BASE_URL } else { 'https://github.com/AlazBatu/dingo/releases' }
$Version = if ($env:DINGO_VERSION) { $env:DINGO_VERSION } else { '0.1.0-beta.1' }

$rawArch = $env:PROCESSOR_ARCHITECTURE
$arch = switch -Regex ($rawArch) {
    'ARM64' { 'arm64' }
    'AMD64|x86_64' { 'x64' }
    default { throw "dingo-install: unsupported Windows architecture: $rawArch (x64 and arm64 only)" }
}

$archiveName = "dingo-cli-$Version-windows-$arch-unsigned.zip"
$url = if ($env:DINGO_ZIP_URL) {
    $env:DINGO_ZIP_URL
} elseif ($Version -eq 'latest') {
    "$BaseUrl/latest/download/$archiveName"
} else {
    "$BaseUrl/download/v$Version/$archiveName"
}

$destDir = if ($env:DINGO_INSTALL_DIR) {
    $env:DINGO_INSTALL_DIR
} else {
    Join-Path (Join-Path $env:LOCALAPPDATA 'Dingo') 'bin'
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("dingo-install-{0}" -f [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

try {
    $archive = Join-Path $tmpDir 'dingo.zip'
    Write-Host "Downloading $url"
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $url -OutFile $archive -UseBasicParsing

    $unpackDir = Join-Path $tmpDir 'unpack'
    Expand-Archive -LiteralPath $archive -DestinationPath $unpackDir -Force

    $binary = Get-ChildItem -Path $unpackDir -Filter 'dingo.exe' -Recurse -File | Select-Object -First 1
    if (-not $binary) {
        throw 'dingo-install: release archive did not contain dingo.exe'
    }

    if (-not (Test-Path -LiteralPath $destDir)) {
        New-Item -ItemType Directory -Path $destDir -Force | Out-Null
    }

    $dest = Join-Path $destDir 'dingo.exe'
    $staged = Join-Path $destDir (".dingo.new.{0}.exe" -f [System.Guid]::NewGuid().ToString('N'))
    Copy-Item -LiteralPath $binary.FullName -Destination $staged -Force
    Move-Item -LiteralPath $staged -Destination $dest -Force

    Write-Host "Installed $dest"

    # Add to User PATH if missing
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @()
    if ($userPath) { $parts = $userPath -split ';' | Where-Object { $_ } }
    if (($parts | ForEach-Object { $_.TrimEnd('\') }) -notcontains $destDir.TrimEnd('\')) {
        $newUserPath = if ($userPath) { "$userPath;$destDir" } else { $destDir }
        [Environment]::SetEnvironmentVariable('Path', $newUserPath, 'User')
        $env:Path = "$env:Path;$destDir"
        Write-Host "Added $destDir to your User PATH (restart open terminals to pick it up)."
    }

    $ver = & $dest --version
    if ($LASTEXITCODE -eq 0) {
        Write-Host "Dingo ($ver) is ready."
    } else {
        Write-Warning "$dest --version exited with code $LASTEXITCODE"
    }
} finally {
    if (Test-Path -LiteralPath $tmpDir) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
