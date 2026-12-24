#Requires -Version 5.1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# Dingo installer for Windows.
# Downloads the command line tool and the desktop app from GitHub Releases, verifies
# their SHA-256 checksums and installs both for the current user.
# DINGO_CLI_ONLY=1 leaves the desktop app out.

[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

$BaseUrl = if ($env:DINGO_BASE_URL) { $env:DINGO_BASE_URL } else { 'https://github.com/AlazBatu/dingo/releases' }
$Version = if ($env:DINGO_VERSION) { $env:DINGO_VERSION } else { '0.1.4' }

$rawArch = $env:PROCESSOR_ARCHITECTURE
$arch = switch -Regex ($rawArch) {
    'ARM64' { 'arm64' }
    'AMD64|x86_64' { 'x64' }
    default { throw "dingo-install: unsupported Windows architecture: $rawArch (x64 and arm64 only)" }
}
# There is no ARM build. Windows 11 on ARM runs x64 programs, Windows 10 on ARM does not.
if ($arch -eq 'arm64' -and -not $env:DINGO_ZIP_URL) {
    if ([Environment]::OSVersion.Version.Build -lt 22000) {
        throw 'dingo-install: Dingo has no build for ARM, and only Windows 11 can run the x64 build on ARM'
    }
    Write-Host 'This is a computer with an ARM processor. Dingo has no ARM build, so this installs the x64 build, which Windows 11 runs through emulation.'
    $arch = 'x64'
}

# .NET instead of Get-FileHash and Expand-Archive: Windows PowerShell does not find those when it
# was started from PowerShell 7, which hands it the folder of its own modules.
function Get-Sha256([string] $Path) {
    $sha256 = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try { return [BitConverter]::ToString($sha256.ComputeHash($stream)).Replace('-', '') }
    finally { $stream.Dispose(); $sha256.Dispose() }
}

function Get-VerifiedFile([string] $Uri, [string] $Path, [string] $Sha256) {
    Write-Host "Downloading $Uri"
    # Windows PowerShell 5.1 draws a progress bar that makes large downloads very slow.
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -Uri $Uri -OutFile $Path -UseBasicParsing
    if (-not $Sha256) { return }
    $actual = Get-Sha256 $Path
    if ($actual -ne $Sha256) {
        throw "dingo-install: checksum mismatch for $Uri (expected $Sha256, got $actual); nothing was installed"
    }
    Write-Host "Verified SHA-256 $actual"
}

# Starts a program and returns what it prints. The builds are not signed yet, and some companies
# let Windows block such programs. That is for their IT department to decide, not for this script.
function Invoke-NewProgram([string] $Path, [string] $Argument, [string] $Consequence) {
    try {
        $output = & $Path $Argument
        if ($LASTEXITCODE -eq 0) { return $output }
        $why = "it exited with code $LASTEXITCODE"
    } catch {
        $why = $_.Exception.Message
    }
    throw "dingo-install: Windows did not run the new program ($why). $Consequence If your company manages this computer, its security software may have blocked it: ask your IT department to allow Dingo $Version."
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

    # The desktop app is published for x64 only, and a custom zip has no app next to it.
    $installApp = $env:DINGO_CLI_ONLY -ne '1' -and -not $env:DINGO_ZIP_URL -and $arch -eq 'x64'
    $appName = "dingo-desktop-$Version-windows-x64-unsigned.exe"
    $appDir = Join-Path $env:LOCALAPPDATA 'Dingo'
    if ($installApp) {
        # Windows cannot replace a program that runs.
        $running = @(Get-Process -Name 'dingo', 'dingo-desktop' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and (Split-Path -Parent $_.Path) -eq $appDir })
        if ($running.Count -gt 0) {
            throw "dingo-install: Dingo is open (process $($running.Id -join ', ')). Quit it and run this command again."
        }
    }

    # Decide what the downloads must hash to before downloading them. $null means the
    # user explicitly opted out.
    $sums = @{}
    if ($env:DINGO_SKIP_CHECKSUM -eq '1') {
        Write-Warning 'DINGO_SKIP_CHECKSUM=1, installing UNVERIFIED downloads.'
    } elseif ($env:DINGO_ZIP_URL) {
        if (-not $env:DINGO_SHA256) {
            throw 'dingo-install: DINGO_ZIP_URL needs DINGO_SHA256 set to the archive checksum (or DINGO_SKIP_CHECKSUM=1 to install it unverified)'
        }
    } elseif ($installApp -or -not $env:DINGO_SHA256) {
        $sumsUrl = "$releaseUrl/SHA256SUMS.txt"
        $sumsFile = Join-Path $tmpDir 'SHA256SUMS.txt'
        try {
            Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsFile -UseBasicParsing
        } catch {
            throw "dingo-install: could not download checksums, refusing to install unverified: $sumsUrl ($_)"
        }
        foreach ($line in Get-Content -LiteralPath $sumsFile) {
            $hash, $name = $line -split '\s+\*?', 2
            if ($name) { $sums[$name] = $hash }
        }
        if (-not $env:DINGO_SHA256 -and -not $sums[$archiveName]) {
            throw "dingo-install: no checksum for $archiveName in $sumsUrl (this platform may not have a release build)"
        }
        if ($installApp -and -not $sums[$appName]) {
            throw "dingo-install: no checksum for $appName in $sumsUrl (set DINGO_CLI_ONLY=1 to install only the command line tool)"
        }
    }
    $expected = if ($env:DINGO_SHA256) { $env:DINGO_SHA256 } elseif ($env:DINGO_ZIP_URL) { $null } else { $sums[$archiveName] }

    $destDir = if ($env:DINGO_INSTALL_DIR) {
        $env:DINGO_INSTALL_DIR
    } else {
        Join-Path (Join-Path $env:LOCALAPPDATA 'Dingo') 'bin'
    }

    $archive = Join-Path $tmpDir 'dingo.zip'
    Get-VerifiedFile $url $archive $expected
    if ($installApp) {
        $setup = Join-Path $tmpDir $appName
        Get-VerifiedFile "$releaseUrl/$appName" $setup $sums[$appName]
    }

    $unpackDir = Join-Path $tmpDir 'unpack'
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::ExtractToDirectory($archive, $unpackDir)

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
    # The program that works stays until the new one has shown that it runs here.
    try {
        $ver = Invoke-NewProgram $staged '--version' 'Nothing was changed.'

        # The app before the command line tool: if its installer fails, both stay as they were.
        if ($installApp) {
            Write-Host 'Installing the desktop app...'
            try {
                $process = Start-Process -FilePath $setup -ArgumentList '/S' -Wait -PassThru
            } catch {
                throw "dingo-install: Windows did not run the installer of the desktop app ($($_.Exception.Message)). Nothing was changed. If your company manages this computer, ask your IT department to allow Dingo $Version."
            }
            $app = Join-Path $appDir 'dingo-desktop.exe'
            if ($process.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $app)) {
                throw "dingo-install: the desktop app was not installed (exit code $($process.ExitCode)). Download it from $BaseUrl/tag/v$Version"
            }
            Write-Host "Installed the desktop app: $app"
        }
    } catch {
        Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
        throw
    }

    # A running dingo.exe cannot be overwritten, but it can be renamed. The next install
    # deletes what is left of it.
    Get-ChildItem -Path $destDir -Filter '.dingo.old.*.exe' -Force | Remove-Item -Force -ErrorAction SilentlyContinue
    if (Test-Path -LiteralPath $dest) {
        $old = Join-Path $destDir (".dingo.old.{0}.exe" -f [System.Guid]::NewGuid().ToString('N'))
        Move-Item -LiteralPath $dest -Destination $old -Force
        try {
            Move-Item -LiteralPath $staged -Destination $dest -Force
        } catch {
            Move-Item -LiteralPath $old -Destination $dest -Force
            throw
        }
        Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
    } else {
        Move-Item -LiteralPath $staged -Destination $dest -Force
    }

    Write-Host "Installed the command line tool: $dest"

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

    Write-Host ''
    if ($installApp) {
        Write-Host "$ver is ready. Open Dingo from the Start menu, or run 'dingo' in a project folder."
    } else {
        Write-Host "$ver is ready. This is the command line tool. Run 'dingo web' in a project folder to open it in the browser."
        Write-Host "Desktop app: $BaseUrl"
    }
} finally {
    if (Test-Path -LiteralPath $tmpDir) {
        Remove-Item -LiteralPath $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
