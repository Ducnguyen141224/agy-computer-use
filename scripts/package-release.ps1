<#
.SYNOPSIS
    Packages a zero-dependency Windows x64 GitHub Release bundle (`agy-computer-use-windows-x64.zip` + `.sha256`).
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
if (-not (Test-Path -LiteralPath $exeFile)) {
    throw "Missing release binary at $exeFile"
}

[IO.Directory]::CreateDirectory($OutDir) | Out-Null
$zipName = 'agy-computer-use-windows-x64.zip'
$zipPath = Join-Path $OutDir $zipName
$shaPath = Join-Path $OutDir ($zipName + '.sha256')
if (Test-Path -LiteralPath $zipPath) { Remove-Item -Force -LiteralPath $zipPath }
if (Test-Path -LiteralPath $shaPath) { Remove-Item -Force -LiteralPath $shaPath }

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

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

        foreach ($f in @('install.ps1', 'caidatnhanh.bat', 'capnhat.bat', 'cai-extension-chrome.bat', 'README.md')) {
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

$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash.ToLowerInvariant()
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[IO.File]::WriteAllText($shaPath, "$hash  $zipName`n", $utf8NoBom)

$ver = (& $exeFile --version) -join ''
$sizeMb = [Math]::Round(((Get-Item -LiteralPath $zipPath).Length / 1MB), 2)
Write-Host "Packaged $ver -> $zipPath ($sizeMb MB)"
Write-Host "SHA-256: $hash ($shaPath)"
