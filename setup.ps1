[CmdletBinding()]
param(
    [switch]$Register,
    [switch]$InstallPlugin,
    [switch]$SkipBuild,
    [switch]$UsePrebuilt,
    [string]$ConfigPath = (Join-Path $env:USERPROFILE '.gemini\antigravity\mcp_config.json')
)
$ErrorActionPreference = 'Stop'
$customConfigBound = $PSBoundParameters.ContainsKey('ConfigPath')
$projectRoot = $PSScriptRoot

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

$binExe = Join-Path $projectRoot 'bin\agy-computer-use.exe'
$binDll = Join-Path $projectRoot 'bin\agy_desktop.dll'
$targetExe = Join-Path $projectRoot 'target\release\agy-computer-use.exe'
$targetDll = Join-Path $projectRoot 'target\release\agy_desktop.dll'
$hasCargoWorkspace = Test-Path -LiteralPath (Join-Path $projectRoot 'Cargo.toml')

$resolvedConfig = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($ConfigPath)

Push-Location -LiteralPath $projectRoot
try {
    $exePath = $targetExe
    $dllPath = $targetDll

    if ((-not $hasCargoWorkspace) -and (Test-Path -LiteralPath $binExe)) {
        # Extracted prebuilt GitHub Release layout (no Rust toolchain needed)
        $exePath = $binExe
        $dllPath = $binDll
    } elseif (($SkipBuild -or $UsePrebuilt) -and ((Test-Path -LiteralPath $targetExe) -or (Test-Path -LiteralPath $binExe))) {
        if (Test-Path -LiteralPath $targetExe) {
            $exePath = $targetExe
            $dllPath = $targetDll
        } else {
            $exePath = $binExe
            $dllPath = $binDll
        }
    } else {
        $cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
        if ($null -eq $cargoCmd) {
            if (Test-Path -LiteralPath $binExe) {
                $exePath = $binExe
                $dllPath = $binDll
            } elseif (Test-Path -LiteralPath $targetExe) {
                $exePath = $targetExe
                $dllPath = $targetDll
            } else {
                Write-Host '[AGY] Rust toolchain (cargo) not detected on this PC — downloading prebuilt binary from GitHub Releases...'
                & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $projectRoot 'install.ps1')
                exit $LASTEXITCODE
            }
        } else {
            Get-Process agy-computer-use -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -and $_.Path.StartsWith($projectRoot, [StringComparison]::OrdinalIgnoreCase) } |
                Stop-Process -Force -ErrorAction SilentlyContinue
            # Leave the previous binary in place if compilation fails.
            & $cargoCmd.Source build --release --workspace
            if ($LASTEXITCODE -ne 0) { throw 'Pure-Rust workspace build failed.' }
            Get-Process agy-computer-use -ErrorAction SilentlyContinue |
                Where-Object { $_.Path -and $_.Path.StartsWith($projectRoot, [StringComparison]::OrdinalIgnoreCase) } |
                Stop-Process -Force -ErrorAction SilentlyContinue
        }
    }

    if (Test-Path -LiteralPath $dllPath) {
        $ffiBin = Join-Path $projectRoot 'ffi\bin'
        [IO.Directory]::CreateDirectory($ffiBin) | Out-Null
        Copy-Item -Force -LiteralPath $dllPath -Destination (Join-Path $ffiBin 'agy_desktop.dll')
    }

    & powershell.exe -NoProfile -ExecutionPolicy Bypass -File (Join-Path $projectRoot 'scripts\build-plugin.ps1') -ExePath $exePath
    if ($LASTEXITCODE -ne 0) { throw 'Local plugin packaging failed.' }

    $server = [ordered]@{
        command = $exePath
        args = @()
        tools = [ordered]@{
            desktop_system = [ordered]@{ eager = $true }
            desktop_windows = [ordered]@{ eager = $true }
        }
    }
    $example = [ordered]@{ mcpServers = [ordered]@{ 'agy-computer-use' = $server } }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    [IO.File]::WriteAllText((Join-Path $projectRoot 'antigravity.mcp.json'), ($example | ConvertTo-Json -Depth 20), $utf8)

    if ($Register) {
        $existingText = $null
        $config = [ordered]@{}
        if ([IO.File]::Exists($resolvedConfig)) {
            $existingText = [IO.File]::ReadAllText($resolvedConfig)
            if ([string]::IsNullOrWhiteSpace($existingText)) {
                throw 'Existing MCP configuration is empty; no changes were made.'
            } else {
                if (-not $existingText.TrimStart().StartsWith('{')) { throw 'MCP configuration must be a JSON object; no changes were made.' }
                $existingObject = $existingText | ConvertFrom-Json
                if ($existingObject -isnot [PSCustomObject]) { throw 'MCP configuration must be a JSON object; no changes were made.' }
                foreach ($property in $existingObject.PSObject.Properties) { $config[$property.Name] = $property.Value }
            }
        }
        $servers = [ordered]@{}
        if ($config.Contains('mcpServers')) {
            if ($null -eq $config['mcpServers'] -or $config['mcpServers'] -isnot [PSCustomObject]) { throw 'mcpServers must be a JSON object; no changes were made.' }
            foreach ($property in $config['mcpServers'].PSObject.Properties) { $servers[$property.Name] = $property.Value }
        }
        $servers['agy-computer-use'] = $server
        $config['mcpServers'] = $servers
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($resolvedConfig)) | Out-Null
        $stagedConfig = "$resolvedConfig.stage.$([Guid]::NewGuid().ToString('N'))"
        try {
            [IO.File]::WriteAllText($stagedConfig, ($config | ConvertTo-Json -Depth 100), $utf8)
            if ([IO.File]::Exists($resolvedConfig)) {
                if (($null -eq $existingText) -or ([IO.File]::ReadAllText($resolvedConfig) -cne $existingText)) {
                    throw 'MCP configuration changed during registration; retry.'
                }
                [IO.File]::Replace($stagedConfig, $resolvedConfig, "$resolvedConfig.bak")
            } else {
                [IO.File]::Move($stagedConfig, $resolvedConfig)
            }
        } finally {
            Remove-Item -LiteralPath $stagedConfig -Force -ErrorAction SilentlyContinue
        }
        Write-Host "Registered agy-computer-use in $resolvedConfig."
    } else {
        Write-Host 'Ready. Run caidatnhanh.bat or .\setup.ps1 -Register -InstallPlugin to install automatically.'
    }

    if ($InstallPlugin -and -not $customConfigBound) {
        $pluginSrc = Join-Path $projectRoot 'plugin'
        $pluginDst = Join-Path $env:USERPROFILE '.gemini\config\plugins\agy-computer-use'
        $agyCmd = Get-Command agy -ErrorAction SilentlyContinue
        $installedViaCli = $false
        if ($null -ne $agyCmd) {
            try {
                & $agyCmd.Source plugin install $pluginSrc 2>$null | Out-Null
                if ($LASTEXITCODE -eq 0) { $installedViaCli = $true }
            } catch {}
        }
        if (-not $installedViaCli) {
            New-Item -ItemType Directory -Force -Path $pluginDst | Out-Null
            & robocopy $pluginSrc $pluginDst /MIR /NFL /NDL /NJH /NJS /NP | Out-Null
            if ($LASTEXITCODE -ge 8) { throw 'Failed to copy plugin bundle to Antigravity plugins directory.' }
        }
        Write-Host "Installed Antigravity plugin at $pluginDst."

        $extDir = Join-Path $projectRoot 'extension'
        $extProbe = & $exePath --setup-extension
        $installedProfiles = @()
        try { $installedProfiles = ($extProbe | ConvertFrom-Json).installed_profiles } catch {}
        if ($installedProfiles -and $installedProfiles.Count -gt 0) {
            Write-Host ("AGY Chrome Extension: READY (installed in " + ($installedProfiles -join ', ') + "; zero-prompt Antigravity tab group active).")
        } else {
            try { Set-Clipboard -Value $extDir } catch {}
            Write-Host "Copied extension path '$extDir' to Clipboard."
            Write-Host "Open chrome://extensions -> enable Developer mode -> click 'Load unpacked' -> press Ctrl+V to install once (never asks for browser permission again)."
        }
    }
} finally {
    Pop-Location
}
