#Requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Dingo CLI installer for Windows (x64 / arm64).
# Downloads the release zip from GitHub Releases, verifies its SHA-256 checksum,
# and installs dingo.exe cleanly.

[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$BaseUrl = if ($env:DINGO_BASE_URL) { $env:DINGO_BASE_URL } else { 'https://github.com/AlazBatu/dingo/releases' }
$Version = if ($env:DINGO_VERSION) { $env:DINGO_VERSION } else { '0.1.0-beta.1' }

$rawArch = $env:PROCESSOR_ARCHITECTURE
$arch = switch -Regex ($rawArch) {
    'ARM64' { 'arm64' }
    'AMD64|x86_64' { 'x64' }
    default { throw "dingo-install: unsupported Windows architecture: $rawArch (x64 and arm64 only)" }
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("dingo-install-{0}" -f [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

try {
    if ($env:DINGO_ZIP_URL) {
        $url = $env:DINGO_ZIP_URL
    } else {
        if ($Version -eq 'latest') {
            $apiUrl = if ($env:DINGO_API_URL) {
                $env:DINGO_API_URL
            } elseif (-not $env:DINGO_BASE_URL) {
                'https://api.github.com/repos/AlazBatu/dingo/releases?per_page=100'
            } else {
                throw 'dingo-install: cannot resolve the latest version from DINGO_BASE_URL; set DINGO_VERSION to an exact version, or DINGO_API_URL to a GitHub-style releases list'
            }
            # Newest stable release, or the newest pre-release when no stable release
            # exists. GitHub's own /releases/latest returns 404 in that case.
            $releases = Invoke-RestMethod -Uri $apiUrl -UseBasicParsing
            $release = $releases | Where-Object { -not $_.prerelease } | Select-Object -First 1
            if (-not $release) { $release = $releases | Select-Object -First 1 }
            if (-not $release) { throw "dingo-install: no published release found at $apiUrl" }
            $Version = $release.tag_name -replace '^v', ''
        }
        if ($Version -notmatch '^[0-9A-Za-z.+_-]+$') {
            throw "dingo-install: invalid version: $Version"
        }
        $archiveName = "dingo-cli-$Version-windows-$arch-unsigned.zip"
        $releaseUrl = "$BaseUrl/download/v$Version"
        $url = "$releaseUrl/$archiveName"
    }

    # Decide what the archive must hash to before downloading it. $null means the
    # user explicitly opted out.
    $expected = $null
    if ($env:DINGO_SHA256) {
        $expected = $env:DINGO_SHA256
    } elseif ($env:DINGO_SKIP_CHECKSUM -eq '1') {
        Write-Warning 'DINGO_SKIP_CHECKSUM=1, installing an UNVERIFIED archive.'
    } elseif ($env:DINGO_ZIP_URL) {
        throw 'dingo-install: DINGO_ZIP_URL needs DINGO_SHA256 set to the archive checksum (or DINGO_SKIP_CHECKSUM=1 to install it unverified)'
    } else {
        $sumsUrl = "$releaseUrl/SHA256SUMS.txt"
        $sumsFile = Join-Path $tmpDir 'SHA256SUMS.txt'
        try {
            Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsFile -UseBasicParsing
        } catch {
            throw "dingo-install: could not download checksums, refusing to install unverified: $sumsUrl ($_)"
        }
        foreach ($line in Get-Content -LiteralPath $sumsFile) {
            $hash, $name = $line -split '\s+\*?', 2
            if ($name -eq $archiveName) { $expected = $hash; break }
        }
        if (-not $expected) {
            throw "dingo-install: no checksum for $archiveName in $sumsUrl (this platform may not have a release build)"
        }
    }

    $destDir = if ($env:DINGO_INSTALL_DIR) {
        $env:DINGO_INSTALL_DIR
    } else {
        Join-Path (Join-Path $env:LOCALAPPDATA 'Dingo') 'bin'
    }

    $archive = Join-Path $tmpDir 'dingo.zip'
    Write-Host "Downloading $url"
    Invoke-WebRequest -Uri $url -OutFile $archive -UseBasicParsing

    if ($expected) {
        $actual = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
        if ($actual -ne $expected) {
            throw "dingo-install: checksum mismatch for $url (expected $expected, got $actual); nothing was installed"
        }
        Write-Host "Verified SHA-256 $actual"
    }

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
