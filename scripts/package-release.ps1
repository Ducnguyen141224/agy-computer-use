<#
.SYNOPSIS
    Packages zero-dependency Windows x64 GitHub Release assets:
      1. dist\AGY-Computer-Use-Setup-x64.exe (+ .sha256) — 1-click Pure-Rust Win32 GUI Installer with embedded verified payload
      2. dist\agy-computer-use-windows-x64.zip (+ .sha256) — Silent Background Auto-Updater payload archive
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [string]$ReleaseBinDir,
    [string]$OutDir
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot

$extraPaths = @(
    (Join-Path (Split-Path -Parent $projectRoot) '.toolchains\llvm-mingw\bin'),
    (Join-Path $env:LOCALAPPDATA 'llvm-mingw\bin'),
    (Join-Path $env:USERPROFILE '.cargo\bin')
)
foreach ($ep in $extraPaths) {
    if ((Test-Path -LiteralPath $ep) -and ($env:PATH -notlike "*$ep*")) {
        $env:PATH = "$ep;$env:PATH"
    }
}

if (-not $OutDir) {
    $OutDir = Join-Path $projectRoot 'dist'
}
if (-not $ReleaseBinDir) {
    $ReleaseBinDir = Join-Path $projectRoot 'target\release'
}

if (-not $SkipBuild) {
    Push-Location -LiteralPath $projectRoot
    try {
        & cargo build --release --workspace
        if ($LASTEXITCODE -ne 0) { throw 'Release build failed.' }
    } finally {
        Pop-Location
    }
}

$exeFile = Join-Path $ReleaseBinDir 'agy-computer-use.exe'
$dllFile = Join-Path $ReleaseBinDir 'agy_desktop.dll'
$installerStub = Join-Path $ReleaseBinDir 'agy-installer.exe'
if (-not (Test-Path -LiteralPath $exeFile)) {
    throw "Missing release binary at $exeFile"
}
if (-not (Test-Path -LiteralPath $installerStub)) {
    throw "Missing GUI installer stub at $installerStub"
}

[IO.Directory]::CreateDirectory($OutDir) | Out-Null
$zipName = 'agy-computer-use-windows-x64.zip'
$zipPath = Join-Path $OutDir $zipName
$zipShaPath = Join-Path $OutDir ($zipName + '.sha256')

$setupExeName = 'AGY-Computer-Use-Setup-x64.exe'
$setupExePath = Join-Path $OutDir $setupExeName
$setupShaPath = Join-Path $OutDir ($setupExeName + '.sha256')

foreach ($p in @($zipPath, $zipShaPath, $setupExePath, $setupShaPath)) {
    if (Test-Path -LiteralPath $p) { Remove-Item -Force -LiteralPath $p }
}

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

# 1. Build agy-computer-use-windows-x64.zip
$fs = [IO.File]::Open($zipPath, [IO.FileMode]::CreateNew)
try {
    $zip = New-Object System.IO.Compression.ZipArchive($fs, [IO.Compression.ZipArchiveMode]::Create, $false)
    try {
        function Add-ZipFile([string]$SrcPath, [string]$EntryName) {
            $normalized = $EntryName.Replace('\', '/').TrimStart('/')
            [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(
                $zip,
                $SrcPath,
                $normalized,
                [System.IO.Compression.CompressionLevel]::Optimal
            ) | Out-Null
        }

        function Add-ZipDir([string]$SrcDir, [string]$EntryPrefix) {
            $baseFull = [IO.Path]::GetFullPath($SrcDir).TrimEnd('\')
            Get-ChildItem -LiteralPath $baseFull -Recurse -File | ForEach-Object {
                $rel = $_.FullName.Substring($baseFull.Length).TrimStart('\').Replace('\', '/')
                Add-ZipFile $_.FullName "$EntryPrefix/$rel"
            }
        }

        Add-ZipFile $exeFile 'bin/agy-computer-use.exe'
        if (Test-Path -LiteralPath $dllFile) {
            Add-ZipFile $dllFile 'bin/agy_desktop.dll'
        }
        $headerFile = Join-Path $projectRoot 'ffi\agy_desktop.h'
        if (Test-Path -LiteralPath $headerFile) {
            Add-ZipFile $headerFile 'ffi/agy_desktop.h'
        }

        Add-ZipDir (Join-Path $projectRoot 'extension') 'extension'
        Add-ZipDir (Join-Path $projectRoot '.agent') '.agent'

        foreach ($f in @('install.ps1', 'caidatnhanh.bat', 'capnhat.bat', 'cai-extension-chrome.bat', 'README.md', 'LICENSE', 'THIRD_PARTY_NOTICES.md')) {
            $fp = Join-Path $projectRoot $f
            if (Test-Path -LiteralPath $fp) {
                Add-ZipFile $fp $f
            }
        }
    } finally {
        $zip.Dispose()
    }
} finally {
    $fs.Dispose()
}

$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$zipBytes = [IO.File]::ReadAllBytes($zipPath)
$sha256Alg = [System.Security.Cryptography.SHA256]::Create()
$zipShaRaw = $sha256Alg.ComputeHash($zipBytes)
$zipShaHex = ([BitConverter]::ToString($zipShaRaw) -replace '-', '').ToLowerInvariant()
[IO.File]::WriteAllText($zipShaPath, "$zipShaHex  $zipName`n", $utf8NoBom)

# 2. Build self-contained 1-click GUI Setup: AGY-Computer-Use-Setup-x64.exe
#    Layout: [agy-installer.exe bytes][ZIP bytes][u64_le zip_len][32-byte raw sha256][10-byte ASCII "AGYSETUPV1"]
$stubBytes = [IO.File]::ReadAllBytes($installerStub)
$lenBytes = [BitConverter]::GetBytes([UInt64]$zipBytes.LongLength)
if (-not [BitConverter]::IsLittleEndian) { [Array]::Reverse($lenBytes) }
$magicBytes = [System.Text.Encoding]::ASCII.GetBytes('AGYSETUPV1')

$outStream = [IO.File]::Open($setupExePath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
try {
    $outStream.Write($stubBytes, 0, $stubBytes.Length)
    $outStream.Write($zipBytes, 0, $zipBytes.Length)
    $outStream.Write($lenBytes, 0, $lenBytes.Length)
    $outStream.Write($zipShaRaw, 0, $zipShaRaw.Length)
    $outStream.Write($magicBytes, 0, $magicBytes.Length)
} finally {
    $outStream.Dispose()
}

$setupShaHex = (Get-FileHash -Algorithm SHA256 -LiteralPath $setupExePath).Hash.ToLowerInvariant()
[IO.File]::WriteAllText($setupShaPath, "$setupShaHex  $setupExeName`n", $utf8NoBom)

$ver = (& $exeFile --version) -join ''
$setupMb = [Math]::Round(((Get-Item -LiteralPath $setupExePath).Length / 1MB), 2)
$zipMb = [Math]::Round(((Get-Item -LiteralPath $zipPath).Length / 1MB), 2)
Write-Host "Packaged 1-click GUI Installer: $setupExePath ($setupMb MB, SHA-256: $setupShaHex)"
Write-Host "Packaged Auto-Update Archive:   $zipPath ($zipMb MB, SHA-256: $zipShaHex)"
Write-Host "Runtime Version: $ver"
