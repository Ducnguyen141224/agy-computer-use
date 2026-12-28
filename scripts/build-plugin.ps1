[CmdletBinding()]
param(
    [string]$ExePath
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
if (-not $ExePath) {
    $binCandidate = Join-Path $projectRoot 'bin\agy-computer-use.exe'
    $targetCandidate = Join-Path $projectRoot 'target\release\agy-computer-use.exe'
    if (Test-Path -LiteralPath $targetCandidate) {
        $ExePath = $targetCandidate
    } elseif (Test-Path -LiteralPath $binCandidate) {
        $ExePath = $binCandidate
    } else {
        $ExePath = $targetCandidate
    }
}
$target = Join-Path $projectRoot 'plugin'
if (Test-Path -LiteralPath $target) {
    Remove-Item -Recurse -Force -LiteralPath $target
}

$utf8 = New-Object System.Text.UTF8Encoding($false)
function Write-Utf8File([string]$Path, [string]$Text) {
    $dir = [IO.Path]::GetDirectoryName($Path)
    if ($dir) { [IO.Directory]::CreateDirectory($dir) | Out-Null }
    [IO.File]::WriteAllText($Path, $Text, $utf8)
}

$pkgVersion = '1.4.0'
$cargoToml = Join-Path $projectRoot 'Cargo.toml'
if (Test-Path -LiteralPath $cargoToml) {
    $cargoText = [IO.File]::ReadAllText($cargoToml)
    if ($cargoText -match '(?m)^\s*version\s*=\s*"([^"]+)"') {
        $pkgVersion = $Matches[1]
    }
} elseif (Test-Path -LiteralPath $ExePath) {
    try {
        $verOut = (& $ExePath --version 2>$null) -join ''
        if ($verOut -match '(\d+\.\d+\.\d+[^\s]*)') {
            $pkgVersion = $Matches[1]
        }
    } catch {}
}

$pluginManifest = [ordered]@{
    '$schema' = 'https://antigravity.google/schemas/v1/plugin.json'
    name = 'agy-computer-use'
    displayName = 'Windows Computer Use'
    version = $pkgVersion
    repository = 'https://github.com/Ducnguyen141224/agy-computer-use'
    license = 'MIT'
    author = [ordered]@{
        name = 'Duc Nguyen'
        url = 'https://github.com/Ducnguyen141224'
    }
    description = 'Pure-Rust Windows UIA3 + Local Windows OCR desktop and signed-in Chrome computer use with Set-of-Marks, 180Hz smooth visual indicators, action diffs and QuickJS workflows.'
    logo = 'assets/logo.svg'
    suggestedPrompts = @(
        'Mở Calculator trên Windows, tính 125 * 48 và kiểm tra kết quả hiển thị',
        'Mở tab mới trong Chrome đang chạy, lướt trang và tóm tắt nội dung chính',
        'Kiểm tra các cửa sổ đang mở trên màn hình và chụp Set-of-Marks cửa sổ cần thao tác'
    )
}
Write-Utf8File (Join-Path $target 'plugin.json') (($pluginManifest | ConvertTo-Json -Depth 10) + "`n")

$mcpConfig = [ordered]@{
    mcpServers = [ordered]@{
        'agy-computer-use' = [ordered]@{
            command = $ExePath
            args = @()
            tools = [ordered]@{
                desktop_system = [ordered]@{ eager = $true }
                desktop_windows = [ordered]@{ eager = $true }
            }
        }
    }
}
Write-Utf8File (Join-Path $target 'mcp_config.json') (($mcpConfig | ConvertTo-Json -Depth 10) + "`n")

Write-Utf8File (Join-Path $target 'assets\logo.svg') ([IO.File]::ReadAllText((Join-Path $projectRoot '.agent\assets\logo.svg')))
Write-Utf8File (Join-Path $target 'rules\AGENTS.md') ([IO.File]::ReadAllText((Join-Path $projectRoot '.agent\rules\AGENTS.md')))
Write-Utf8File (Join-Path $target 'agents\computer-operator.md') ([IO.File]::ReadAllText((Join-Path $projectRoot '.agent\agents\computer-operator.md')))
Write-Utf8File (Join-Path $target 'skills\agy-computer-use\SKILL.md') ([IO.File]::ReadAllText((Join-Path $projectRoot '.agent\skills\agy-computer-use\SKILL.md')))

if (Test-Path -LiteralPath $ExePath) {
    $guidesJson = & $ExePath --export-guides
    if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace($guidesJson)) {
        $guidesObj = $guidesJson | ConvertFrom-Json
        foreach ($prop in $guidesObj.PSObject.Properties) {
            Write-Utf8File (Join-Path $target ("skills\agy-computer-use\references\" + $prop.Name + ".md")) ([string]$prop.Value + "`n")
        }
    }
}

$readmeText = "AGY Computer Use for Windows v$pkgVersion (Pure Rust)`n`nLicensed under the MIT License (Copyright (c) 2026 Duc Nguyen).`nThis local plugin uses the built native Rust runtime at $ExePath. Run `"$ExePath`" --update or capnhat.bat anytime to check for and install updates.`n"
Write-Utf8File (Join-Path $target 'README.md') $readmeText
$licPath = Join-Path $projectRoot 'LICENSE'
if (Test-Path -LiteralPath $licPath) {
    Write-Utf8File (Join-Path $target 'LICENSE') ([IO.File]::ReadAllText($licPath))
}

$dllSrc = Join-Path (Split-Path -Parent $ExePath) 'agy_desktop.dll'
if (Test-Path -LiteralPath $dllSrc) {
    $ffiBin = Join-Path $projectRoot 'ffi\bin'
    [IO.Directory]::CreateDirectory($ffiBin) | Out-Null
    Copy-Item -Force -LiteralPath $dllSrc -Destination (Join-Path $ffiBin 'agy_desktop.dll')
}

Write-Host "Built local Antigravity plugin v$pkgVersion at $target"
