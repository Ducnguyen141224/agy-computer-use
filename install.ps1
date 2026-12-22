<#
.SYNOPSIS
    Zero-dependency installer & upgrader for AGY Computer Use (Pure Rust) on Windows x64.
.DESCRIPTION
    Installs or updates AGY Computer Use into %LOCALAPPDATA%\agy-computer-use without requiring
    Rust, Cargo, Node.js, or .NET. Works both remotely (`irm .../install.ps1 | iex`) and locally
    from an extracted GitHub Release `.zip`.
#>
[CmdletBinding()]
param(
    [string]$InstallDir = $(if ($env:AGY_INSTALL_DIR) { $env:AGY_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'agy-computer-use' }),
    [string]$Repo = 'Ducnguyen141224/agy-computer-use',
    [string]$Version = 'latest',
    [switch]$NoPath
)
$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Copy-SafeBinary([string]$Source, [string]$Destination) {
    $parent = [IO.Path]::GetDirectoryName($Destination)
    if ($parent) {
        [IO.Directory]::CreateDirectory($parent) | Out-Null
        Get-ChildItem -LiteralPath $parent -Filter '*.old.*' -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
    }
    $nonce = [Guid]::NewGuid().ToString('N')
    $new = "$Destination.stage.$nonce"
    $old = "$Destination.recovery.$nonce"
    try {
        [IO.File]::Copy($Source, $new, $false)
        if ([IO.File]::Exists($Destination)) {
            # Preserve the original until the complete staged file is in place.
            [IO.File]::Move($Destination, $old)
            try { [IO.File]::Move($new, $Destination) }
            catch {
                $installError = $_
                try { [IO.File]::Move($old, $Destination) }
                catch { throw "Could not restore '$Destination'; original retained at '$old': $_" }
                throw $installError
            }
            # A running executable may stay mapped until it exits; rename it to
            # `.old.<pid>.<ts>` so cleanup_stale_old_binaries removes it later.
            Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
            if ([IO.File]::Exists($old)) {
                $retired = "$Destination.old.$PID.$([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds())"
                try { [IO.File]::Move($old, $retired) } catch {}
            }
        } else {
            [IO.File]::Move($new, $Destination)
        }
    } finally {
        Remove-Item -LiteralPath $new -Force -ErrorAction SilentlyContinue
    }
}

$scriptDir = if ($PSScriptRoot) { $PSScriptRoot } else { '' }
$localBundleExe = if ($scriptDir) { Join-Path $scriptDir 'bin\agy-computer-use.exe' } else { '' }
$tempStage = $null
$sourceRoot = $null

try {
    if ($localBundleExe -and (Test-Path -LiteralPath $localBundleExe) -and $Version -eq 'latest') {
        $sourceRoot = $scriptDir
        Write-Host "[AGY] Installing from local prebuilt package at $sourceRoot..."
    } else {
        $apiUrl = if ($Version -eq 'latest') {
            "https://api.github.com/repos/$Repo/releases/latest"
        } else {
            $tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
            "https://api.github.com/repos/$Repo/releases/tags/$tag"
        }

        Write-Host "[AGY] Checking GitHub Releases ($Repo - $Version)..."
        $headers = @{
            'User-Agent' = 'agy-computer-use-installer'
            'Accept'     = 'application/vnd.github+json'
        }
        $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers -Method Get
        $tagName = [string]$release.tag_name
        $zipAsset = $release.assets | Where-Object { $_.name -eq 'agy-computer-use-windows-x64.zip' } | Select-Object -First 1
        if (-not $zipAsset) {
            $zipAsset = $release.assets | Where-Object { $_.name -like '*windows-x64.zip' } | Select-Object -First 1
        }
        if (-not $zipAsset) {
            throw "Release $tagName does not contain agy-computer-use-windows-x64.zip."
        }
        $shaAsset = $release.assets | Where-Object { $_.name -eq ($zipAsset.name + '.sha256') } | Select-Object -First 1

        $tempStage = Join-Path ([IO.Path]::GetTempPath()) ("agy-install-" + [Guid]::NewGuid().ToString('N'))
        [IO.Directory]::CreateDirectory($tempStage) | Out-Null
        $zipFile = Join-Path $tempStage $zipAsset.name

        Write-Host "[AGY] Downloading $($zipAsset.name) ($tagName)..."
        Invoke-WebRequest -Uri $zipAsset.browser_download_url -OutFile $zipFile -UseBasicParsing

        if ($shaAsset) {
            $shaFile = Join-Path $tempStage $shaAsset.name
            Invoke-WebRequest -Uri $shaAsset.browser_download_url -OutFile $shaFile -UseBasicParsing
            $shaRaw = ([IO.File]::ReadAllText($shaFile).Trim() -split '\s+')[0].ToLowerInvariant()
            $actualSha = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipFile).Hash.ToLowerInvariant()
            if ($shaRaw -and ($actualSha -ne $shaRaw)) {
                throw "SHA-256 verification failed! Expected $shaRaw, got $actualSha."
            }
            Write-Host "[AGY] Verified SHA-256 checksum ($actualSha)."
        }

        $extractDir = Join-Path $tempStage 'extracted'
        Expand-Archive -LiteralPath $zipFile -DestinationPath $extractDir -Force
        if (Test-Path -LiteralPath (Join-Path $extractDir 'bin\agy-computer-use.exe')) {
            $sourceRoot = $extractDir
        } else {
            $nested = Get-ChildItem -LiteralPath $extractDir -Directory | Select-Object -First 1
            if ($nested -and (Test-Path -LiteralPath (Join-Path $nested.FullName 'bin\agy-computer-use.exe'))) {
                $sourceRoot = $nested.FullName
            } else {
                throw 'Extracted archive does not contain bin\agy-computer-use.exe.'
            }
        }
    }

    $resolvedInstall = [IO.Path]::GetFullPath($InstallDir)
    $destBin = Join-Path $resolvedInstall 'bin'
    [IO.Directory]::CreateDirectory($destBin) | Out-Null

    if ($resolvedInstall.TrimEnd('\') -ne $sourceRoot.TrimEnd('\')) {
        Copy-SafeBinary (Join-Path $sourceRoot 'bin\agy-computer-use.exe') (Join-Path $destBin 'agy-computer-use.exe')
        $srcDll = Join-Path $sourceRoot 'bin\agy_desktop.dll'
        if (Test-Path -LiteralPath $srcDll) {
            Copy-SafeBinary $srcDll (Join-Path $destBin 'agy_desktop.dll')
        }
        foreach ($folder in @('extension', '.agent', 'ffi')) {
            $s = Join-Path $sourceRoot $folder
            if (Test-Path -LiteralPath $s) {
                $d = Join-Path $resolvedInstall $folder
                New-Item -ItemType Directory -Force -Path $d | Out-Null
                & robocopy $s $d /MIR /NFL /NDL /NJH /NJS /NP | Out-Null
            }
        }
        foreach ($file in @('install.ps1', 'caidatnhanh.bat', 'capnhat.bat', 'cai-extension-chrome.bat', 'README.md')) {
            $sf = Join-Path $sourceRoot $file
            if (Test-Path -LiteralPath $sf) {
                Copy-Item -Force -LiteralPath $sf -Destination (Join-Path $resolvedInstall $file)
            }
        }
    }

    $installedExe = Join-Path $destBin 'agy-computer-use.exe'
    & $installedExe --sync-plugin --install-dir $resolvedInstall | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Failed registering Antigravity plugin and MCP configuration.' }

    $extOut = & $installedExe --setup-extension
    $installedProfiles = @()
    try { $installedProfiles = ($extOut | ConvertFrom-Json).installed_profiles } catch {}

    if (-not $NoPath) {
        $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        if (-not $userPath) { $userPath = '' }
        $entries = $userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
        $alreadyInPath = $entries | Where-Object { $_.TrimEnd('\') -ieq $destBin.TrimEnd('\') }
        if (-not $alreadyInPath) {
            $newPath = if ([string]::IsNullOrWhiteSpace($userPath)) { $destBin } else { "$userPath;$destBin" }
            [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
            if ($env:PATH -notlike "*$destBin*") { $env:PATH = "$destBin;$env:PATH" }
            Write-Host "[AGY] Added $destBin to User PATH (`agy-computer-use --update` ready)."
        }
    }

    $verStr = (& $installedExe --version) -join ''
    Write-Host ''
    Write-Host "======================================================================"
    Write-Host "  [HOAN TAT] $verStr da duoc cai dat / cap nhat thanh cong!"
    Write-Host "  Thu muc: $resolvedInstall"
    Write-Host "======================================================================"
    if ($installedProfiles -and $installedProfiles.Count -gt 0) {
        Write-Host "  AGY Chrome Extension: READY ($($installedProfiles -join ', '))"
    } else {
        $extDir = Join-Path $resolvedInstall 'extension'
        try { Set-Clipboard -Value $extDir } catch {}
        Write-Host "  Chrome Extension (1 lan duy nhat): Mo chrome://extensions -> Developer mode -> Load unpacked -> Ctrl+V ($extDir)"
    }
    Write-Host "  Kiem tra nhanh (< 1s): agy-computer-use --self-test"
    Write-Host "  De cap nhat lan sau: chay `agy-computer-use --update` hoac nhap dup `capnhat.bat`."
    Write-Host "  Tai lai Chrome Extension khi nang cap: chrome://extensions -> nut Reload (vong tron) hoac `agy-computer-use --reload-extension`."
    Write-Host "  Bam 'Refresh MCP servers' trong Antigravity de su dung ngay!"
    Write-Host ''
} finally {
    if ($tempStage -and (Test-Path -LiteralPath $tempStage)) {
        Remove-Item -Recurse -Force -LiteralPath $tempStage -ErrorAction SilentlyContinue
    }
}
