<#
.SYNOPSIS
  Build a release krino.exe and package it with its docs as dist\krino-<version>-windows-x64.zip,
  plus a .sha256 file next to it.
.PARAMETER SkipBuild
  Package the existing target\release\krino.exe without building.
.PARAMETER Offline
  Build with cargo --offline (dependencies already fetched).
#>
param([switch]$SkipBuild, [switch]$Offline)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
    if (-not $SkipBuild) {
        $cargoArgs = @('build', '--release', '--locked')
        if ($Offline) {
            $cargoArgs += @('--offline', '--manifest-path', (Join-Path $root 'Cargo.toml'), '--target-dir', (Join-Path $root 'target'))
            $remaps = @("--remap-path-prefix=$root=krino-src", '-C', 'link-arg=/PDBALTPATH:krino.pdb')
            if ($env:CARGO_HOME) { $remaps += "--remap-path-prefix=$env:CARGO_HOME=cargo-home" }
            $oldEncodedFlags = $env:CARGO_ENCODED_RUSTFLAGS
            $flags = if ($oldEncodedFlags) { $oldEncodedFlags.Split([char]31) }
                     elseif ($env:RUSTFLAGS) { $env:RUSTFLAGS -split '\s+' | Where-Object { $_ } }
                     else { @() }
            try {
                $env:CARGO_ENCODED_RUSTFLAGS = (@($flags) + $remaps) -join [char]31
                Push-Location 'C:\tmp'
                try {
                    & cargo @cargoArgs
                    if ($LASTEXITCODE -ne 0) { throw "cargo $($cargoArgs -join ' ') failed" }
                }
                finally { Pop-Location }
            }
            finally {
                $env:CARGO_ENCODED_RUSTFLAGS = $oldEncodedFlags
            }
        }
        else {
            & cargo @cargoArgs
            if ($LASTEXITCODE -ne 0) { throw "cargo $($cargoArgs -join ' ') failed" }
        }
    }
    $exe = Join-Path $root 'target\release\krino.exe'
    if (-not (Test-Path $exe)) { throw "Missing $exe; build it first or drop -SkipBuild." }

    $name = "krino-$version-windows-x64"
    $dist = Join-Path $root 'dist'
    $stage = Join-Path $dist $name
    if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
    New-Item -ItemType Directory -Path $stage -Force | Out-Null
    Copy-Item $exe $stage
    if (Test-Path 'README.md') { Copy-Item 'README.md' $stage }

    # Sanitize any local paths in distributed text files.
    Get-ChildItem $stage -Recurse -File | Where-Object { $_.Extension -in '.md', '.html', '.ps1' } | ForEach-Object {
        $text = [IO.File]::ReadAllText($_.FullName)
        $text = $text -replace [regex]::Escape($root), '{worktree}'
        $text = $text -replace [regex]::Escape($root.Replace('\', '/')), '{worktree}'
        $text = $text -replace '(?i)[a-z]:\\Users\\[^\\\s<>"''`]+\\[^\r\n<>"''`]*?\\\.worktrees\\[^\\\s<>"''`]+', '{worktree}'
        $text = $text -replace '(?i)[a-z]:\\Users\\[^\\\s<>"''`]+', '{user-home}'
        $text = $text -replace '(?i)[a-z]:/Users/[^/\s<>"''`]+', '{user-home}'
        $text = $text -replace '(?i)(?:krino[/\\])?m4-[0-9a-f]{8}\b', '{candidate-branch}'
        $text = $text -replace '(?i)\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b', '{example-id}'
        [IO.File]::WriteAllText($_.FullName, $text)
    }

    $zip = Join-Path $dist "$name.zip"
    Remove-Item $zip, "$zip.sha256" -Force -ErrorAction SilentlyContinue
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
    Remove-Item $stage -Recurse -Force
    $hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText("$zip.sha256", "$hash  $name.zip`n")
    Write-Output "Packaged $zip ($([math]::Round((Get-Item $zip).Length / 1MB, 1)) MB)"
    Write-Output "SHA-256  $hash"
}
finally {
    Pop-Location
}
