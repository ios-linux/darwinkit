<#
.SYNOPSIS
Zero-UAC one-line Windows 10/11 user installer for ios-linux/darwinkit.

.DESCRIPTION
Downloads the SHA-256-verified portable Windows x86_64 bundle (or installs from -LocalZip),
unpacks cleanly into %LOCALAPPDATA%\darwinkit (overridable via $env:DARWINKIT_HOME or -InstallDir),
and appends <InstallDir>\bin to the current User PATH (HKCU\Environment).

Safety guarantees:
- Zero UAC / Administrator elevation required.
- NEVER creates, reads, or modifies %USERPROFILE%\.wslconfig.
- NEVER modifies C:\Program Files\Git or any system directory.
- Private DLL isolation: bin\ contains only standalone executables and PE64 shims.

.EXAMPLE
irm https://raw.githubusercontent.com/ios-linux/darwinkit/main/scripts/install.ps1 | iex
#>
[CmdletBinding()]
param(
    [string]$Version = 'v1.2.6',
    [string]$InstallDir = $(if ($env:DARWINKIT_HOME) { $env:DARWINKIT_HOME } else { Join-Path $env:LOCALAPPDATA 'darwinkit' }),
    [string]$LocalZip = '',
    [string]$Sha256Sums = '',
    [switch]$NoPathModify
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Get-Sha256Hex {
    param([string]$FilePath)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $stream = [System.IO.File]::OpenRead($FilePath)
        try {
            $hashBytes = $sha.ComputeHash($stream)
        } finally {
            $stream.Dispose()
        }
    } finally {
        $sha.Dispose()
    }
    return ([System.BitConverter]::ToString($hashBytes) -replace '-', '').ToLowerInvariant()
}

function Download-FileFast {
    param([string]$Uri, [string]$OutFile)
    $curl = Get-Command 'curl.exe' -ErrorAction SilentlyContinue
    if ($curl) {
        & $curl.Source -fsSL --connect-timeout 30 --speed-limit 1024 --speed-time 60 --retry 3 --retry-delay 2 -o $OutFile $Uri
        if ($LASTEXITCODE -eq 0 -and (Test-Path $OutFile)) { return }
    }
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 300 -Uri $Uri -OutFile $OutFile
}

function Verify-Sha256 {
    param([string]$FilePath, [string]$SumsFile)
    $fileName = [System.IO.Path]::GetFileName($FilePath)
    $expected = $null
    foreach ($line in (Get-Content -Path $SumsFile)) {
        $trim = $line.Trim()
        if ($trim -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            if ($Matches[2].Trim() -eq $fileName) {
                $expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        throw "SHA256SUMS does not contain an entry for '$fileName'"
    }
    $actual = Get-Sha256Hex -FilePath $FilePath
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for ${fileName}: expected $expected, got $actual"
    }
    Write-Host "SHA-256 verified: $fileName ($actual)"
}

$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("darwinkit-install-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
    if ($LocalZip) {
        if (-not (Test-Path $LocalZip)) { throw "LocalZip not found: $LocalZip" }
        $zipPath = (Resolve-Path $LocalZip).Path
        if ($Sha256Sums) {
            Verify-Sha256 -FilePath $zipPath -SumsFile $Sha256Sums
        }
    } else {
        $verPlain = $Version.TrimStart('v')
        $zipName = "darwinkit-${verPlain}-windows-x86_64.zip"
        $baseUrl = "https://github.com/ios-linux/darwinkit/releases/download/${Version}"
        $zipPath = Join-Path $tmpDir $zipName
        $sumsPath = Join-Path $tmpDir 'SHA256SUMS'
        Write-Host "Downloading $zipName ($Version)..."
        Download-FileFast -Uri "${baseUrl}/SHA256SUMS" -OutFile $sumsPath
        Download-FileFast -Uri "${baseUrl}/${zipName}" -OutFile $zipPath
        Verify-Sha256 -FilePath $zipPath -SumsFile $sumsPath
    }

    $stageDir = Join-Path $tmpDir 'extract'
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [System.IO.Compression.ZipFile]::ExtractToDirectory($zipPath, $stageDir)

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    foreach ($sub in @('bin', 'xtool', 'actool', 'lavapipe', 'kernel')) {
        $src = Join-Path $stageDir $sub
        if (Test-Path $src) {
            $dst = Join-Path $InstallDir $sub
            if (Test-Path $dst) { Remove-Item -Recurse -Force $dst }
            # Use Copy-Item instead of Move-Item so cross-volume installs (e.g. %TEMP% on C:\ -> -InstallDir on D:\) succeed cleanly.
            Copy-Item -Recurse -Force -Path $src -Destination $dst
        }
    }
    $verFile = Join-Path $stageDir 'VERSION'
    if (Test-Path $verFile) {
        Copy-Item -Force $verFile (Join-Path $InstallDir 'VERSION')
    }

    $binDir = Join-Path $InstallDir 'bin'
    if (-not $NoPathModify) {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        $parts = @()
        if ($userPath) { $parts = $userPath -split ';' | Where-Object { $_ -and $_.Trim() -ne '' } }
        $already = $parts | Where-Object { $_.TrimEnd('\') -ieq $binDir.TrimEnd('\') }
        if (-not $already) {
            $newPath = (($parts + $binDir) -join ';')
            [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
            Write-Host "Added $binDir to User PATH."
        }
        if (($env:Path -split ';') -notcontains $binDir) {
            $env:Path = "${binDir};${env:Path}"
        }
    }

    Write-Host ""
    Write-Host "darwinkit installed cleanly to $InstallDir"
    Write-Host "Next steps:"
    Write-Host "  1. Open a new terminal (or use current session) and run: darwinkit doctor"
    Write-Host "  2. Provision toolchains as needed: darwinkit setup --macos --ios --kmp --simulator"
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tmpDir
}
