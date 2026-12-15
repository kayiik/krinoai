<#
.SYNOPSIS
  Install Krino for Windows from a GitHub Release archive (or a local .zip file).
.PARAMETER Version
  Release tag to install (e.g. "v0.7.0") or "latest". Defaults to $env:KRINO_VERSION or "latest".
.PARAMETER Repo
  GitHub repository in "owner/repo" form. Defaults to $env:KRINO_REPO or "kayiik/krinoai".
.PARAMETER InstallDir
  Destination directory for krino.exe. Defaults to $env:KRINO_INSTALL_DIR or "$env:LOCALAPPDATA\Programs\Krino".
.PARAMETER Archive
  Optional path to a locally downloaded krino .zip archive (skips network download).
.PARAMETER ChecksumFile
  Optional path to a local SHA256SUMS.txt or .sha256 file when installing with -Archive.
.PARAMETER NoModifyPath
  Do not add InstallDir to the user's PATH environment variable.
#>
[CmdletBinding()]
param(
    [string]$Version = $(if ($env:KRINO_VERSION) { $env:KRINO_VERSION } else { 'latest' }),
    [string]$Repo = $(if ($env:KRINO_REPO) { $env:KRINO_REPO } else { 'kayiik/krinoai' }),
    [string]$InstallDir = $(if ($env:KRINO_INSTALL_DIR) { $env:KRINO_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\Krino' }),
    [string]$Archive = $(if ($env:KRINO_ARCHIVE) { $env:KRINO_ARCHIVE } else { '' }),
    [string]$ChecksumFile = '',
    [switch]$NoModifyPath = ($env:KRINO_NO_MODIFY_PATH -eq '1')
)

$ErrorActionPreference = 'Stop'

function Assert-Arch {
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($env:PROCESSOR_ARCHITEW6432) { $arch = $env:PROCESSOR_ARCHITEW6432 }
    if ($arch -ne 'AMD64') {
        throw "Unsupported Windows architecture '$arch'. Prebuilt Windows binaries target x86_64 (AMD64); install from source with 'cargo install --path . --locked'."
    }
}

function Verify-Checksum([string]$FilePath, [string]$SumsText, [string]$AssetName) {
    $expected = $null
    foreach ($line in ($SumsText -split "`r?`n")) {
        $trimmed = $line.Trim()
        if (-not $trimmed) { continue }
        if ($trimmed -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $hash = $Matches[1].ToLowerInvariant()
            $name = [IO.Path]::GetFileName($Matches[2].Trim())
            if ($name -eq $AssetName) {
                $expected = $hash
                break
            }
        }
    }
    if (-not $expected) {
        throw "Checksum file did not contain an entry for $AssetName."
    }
    $actual = (Get-FileHash -LiteralPath $FilePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for $AssetName (expected $expected, got $actual)."
    }
    Write-Host "Verified SHA-256 for $AssetName"
}

Assert-Arch

$asset = 'krino-windows-x86_64.zip'
$tempRoot = Join-Path ([IO.Path]::GetTempPath()) ("krino-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tempRoot -Force | Out-Null

try {
    if ($Archive) {
        if (-not (Test-Path -LiteralPath $Archive -PathType Leaf)) {
            throw "Archive not found: $Archive"
        }
        $zipPath = (Resolve-Path -LiteralPath $Archive).Path
        $assetName = [IO.Path]::GetFileName($zipPath)
        if ($ChecksumFile) {
            Verify-Checksum $zipPath (Get-Content -LiteralPath $ChecksumFile -Raw) $assetName
        } elseif (Test-Path -LiteralPath "$zipPath.sha256" -PathType Leaf) {
            Verify-Checksum $zipPath (Get-Content -LiteralPath "$zipPath.sha256" -Raw) $assetName
        }
    } else {
        if ($Repo -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') {
            throw "Invalid repository '$Repo'. Expected 'owner/repo'."
        }
        $baseUrl = if ($Version -eq 'latest') {
            "https://github.com/$Repo/releases/latest/download"
        } else {
            "https://github.com/$Repo/releases/download/$Version"
        }
        $zipPath = Join-Path $tempRoot $asset
        $downloadUrl = "$baseUrl/$asset"
        Write-Host "Downloading $downloadUrl ..."
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -Uri $downloadUrl -OutFile $zipPath -UseBasicParsing

        $sumsUrl = "$baseUrl/SHA256SUMS.txt"
        $sumsPath = Join-Path $tempRoot 'SHA256SUMS.txt'
        # Only a failed checksum *download* may skip verification. A
        # downloaded checksum file that fails verification (mismatch or
        # missing entry) must stop the install, so Verify-Checksum runs
        # outside this try/catch and its throw propagates.
        $sumsDownloaded = $false
        try {
            Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -UseBasicParsing
            $sumsDownloaded = $true
        } catch {
            Write-Warning "SHA256SUMS.txt not available for this release; skipping checksum verification."
        }
        if ($sumsDownloaded) {
            Verify-Checksum $zipPath (Get-Content -LiteralPath $sumsPath -Raw) $asset
        }
    }

    $extractDir = Join-Path $tempRoot 'extract'
    Expand-Archive -LiteralPath $zipPath -DestinationPath $extractDir -Force
    $exe = Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'krino.exe' | Select-Object -First 1
    if (-not $exe) {
        throw "Archive did not contain krino.exe."
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $dest = Join-Path $InstallDir 'krino.exe'
    Copy-Item -LiteralPath $exe.FullName -Destination $dest -Force
    Write-Host "Installed krino.exe to $dest"

    if (-not $NoModifyPath) {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        $entries = @($userPath -split ';' | Where-Object { $_ -and $_.Trim() })
        $normInstall = $InstallDir.TrimEnd('\')
        $already = $entries | Where-Object { $_.TrimEnd('\') -ieq $normInstall }
        if (-not $already) {
            $updated = (@($entries) + $InstallDir) -join ';'
            [Environment]::SetEnvironmentVariable('Path', $updated, 'User')
            Write-Host "Added $InstallDir to your User PATH (open a new terminal to use 'krino')."
        }
        if (($env:Path -split ';' | ForEach-Object { $_.TrimEnd('\') }) -notcontains $normInstall) {
            $env:Path = "$InstallDir;$env:Path"
        }
    }

    $verOut = & $dest --version 2>&1
    Write-Host "Ready: $verOut"
    Write-Host "Next steps:"
    Write-Host "  1. Set your operator access code:  krino setup"
    Write-Host "  2. Run now:                        krino serve --open"
    Write-Host "  3. Or run always-on at logon:      krino service install"
}
finally {
    if (Test-Path -LiteralPath $tempRoot) {
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
