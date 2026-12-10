[CmdletBinding()]
param(
    [switch]$Register,
    [switch]$InstallPlugin,
    [switch]$SkipBuild,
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

$exePath = Join-Path $projectRoot 'target\release\agy-computer-use.exe'
$dllPath = Join-Path $projectRoot 'target\release\agy_desktop.dll'

Push-Location -LiteralPath $projectRoot
try {
    if (-not ($SkipBuild -and (Test-Path -LiteralPath $exePath))) {
        $cargoCmd = Get-Command cargo -ErrorAction Stop
        Get-ChildItem (Split-Path -Parent $exePath) -Filter 'agy-computer-use.exe.old*' -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
        Get-Process agy-computer-use -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and $_.Path.StartsWith($projectRoot, [StringComparison]::OrdinalIgnoreCase) } |
            Stop-Process -Force -ErrorAction SilentlyContinue
        if (Test-Path -LiteralPath $exePath) {
            try {
                Move-Item -Force -LiteralPath $exePath -Destination "$exePath.old.$PID" -ErrorAction Stop
            } catch {}
        }
        & $cargoCmd.Source build --release --workspace
        if ($LASTEXITCODE -ne 0) { throw 'Pure-Rust workspace build failed.' }
        Get-Process agy-computer-use -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and $_.Path.StartsWith($projectRoot, [StringComparison]::OrdinalIgnoreCase) } |
            Stop-Process -Force -ErrorAction SilentlyContinue
        Get-ChildItem (Split-Path -Parent $exePath) -Filter 'agy-computer-use.exe.old*' -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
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
            desktop_windows = [ordered]@{ eager = $true }
        }
    }
    $example = [ordered]@{ mcpServers = [ordered]@{ 'agy-computer-use' = $server } }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    [IO.File]::WriteAllText((Join-Path $projectRoot 'antigravity.mcp.json'), ($example | ConvertTo-Json -Depth 20), $utf8)

    if ($Register) {
        $config = [ordered]@{}
        if (Test-Path -LiteralPath $ConfigPath) {
            $existingText = [IO.File]::ReadAllText($ConfigPath)
            if (-not [string]::IsNullOrWhiteSpace($existingText)) {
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
        $resolvedConfig = [IO.Path]::GetFullPath($ConfigPath)
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($resolvedConfig)) | Out-Null
        [IO.File]::WriteAllText($resolvedConfig, ($config | ConvertTo-Json -Depth 100), $utf8)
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
