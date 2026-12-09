[CmdletBinding()]
param(
    [switch]$Register,
    [switch]$InstallPlugin,
    [string]$ConfigPath = (Join-Path $env:USERPROFILE '.gemini\antigravity\mcp_config.json')
)
$ErrorActionPreference = 'Stop'
$customConfigBound = $PSBoundParameters.ContainsKey('ConfigPath')
$projectRoot = $PSScriptRoot
$nodeCommand = (Get-Command node -ErrorAction Stop).Source
Get-Command dotnet -ErrorAction Stop | Out-Null
Push-Location -LiteralPath $projectRoot
try {
    & npm.cmd ci --no-audit --no-fund
    if ($LASTEXITCODE -ne 0) { throw 'Dependency installation failed.' }
    Get-Process AgyComputerUse -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$projectRoot*" } | Stop-Process -Force -ErrorAction SilentlyContinue
    & dotnet build native/AgyComputerUse.csproj -c Release --nologo
    if ($LASTEXITCODE -ne 0) { throw 'Native helper build failed. Install .NET SDK 10 with the Windows Desktop runtime.' }
    & $nodeCommand (Join-Path $projectRoot 'scripts\build-plugin.mjs')
    if ($LASTEXITCODE -ne 0) { throw 'Local plugin packaging failed.' }
    $server = @{
        command = $nodeCommand
        args = @((Join-Path $projectRoot 'src\server.mjs'))
        tools = @{
            desktop_windows = @{ eager = $true }
            browser_session = @{ eager = $true }
        }
    }
    $example = @{ mcpServers = @{ 'agy-computer-use' = $server } }
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    [IO.File]::WriteAllText((Join-Path $projectRoot 'antigravity.mcp.json'), ($example | ConvertTo-Json -Depth 20), $utf8)
    if ($Register) {
        $config = @{}
        if (Test-Path -LiteralPath $ConfigPath) {
            $existingText = [IO.File]::ReadAllText($ConfigPath)
            if (-not [string]::IsNullOrWhiteSpace($existingText)) {
                $existingObject = $existingText | ConvertFrom-Json
                if ($existingObject -isnot [PSCustomObject]) { throw 'MCP configuration must be a JSON object; no changes were made.' }
                foreach ($property in $existingObject.PSObject.Properties) { $config[$property.Name] = $property.Value }
            }
        }
        $servers = @{}
        if ($config.ContainsKey('mcpServers')) {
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
        $extProbe = & $nodeCommand --input-type=module -e "import { ensureNativeMessagingHostRegistered, findChromeProfilesWithExtension, ensureExtensionHub } from './src/extension-hub.mjs'; ensureNativeMessagingHostRegistered({ force: true }); await ensureExtensionHub().catch(()=>{}); console.log(JSON.stringify(findChromeProfilesWithExtension()));"
        $installedProfiles = @()
        try { $installedProfiles = $extProbe | ConvertFrom-Json } catch {}
        if ($installedProfiles.Count -gt 0) {
            Write-Host ("AGY Chrome Extension: READY (installed in " + ($installedProfiles -join ', ') + "; zero-prompt Antigravity tab group active).")
        } else {
            try { Set-Clipboard -Value $extDir } catch {}
            Write-Host "Copied extension path '$extDir' to Clipboard."
            Write-Host "Open chrome://extensions -> enable Developer mode -> click 'Load unpacked' -> press Ctrl+V to install once (never asks for browser permission again)."
        }
    }
} finally { Pop-Location }
