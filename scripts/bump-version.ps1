<#
.SYNOPSIS
    Synchronizes a new SemVer release version across Cargo.toml, extension/manifest.json, antigravity-plugin/plugin.json, badge SVG, and README.md.
.EXAMPLE
    .\scripts\bump-version.ps1 -Version 1.5.1 -CommitAndTag -Push
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidatePattern('^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$')]
    [string]$Version,
    [switch]$CommitAndTag,
    [switch]$Push
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$utf8 = New-Object System.Text.UTF8Encoding($false)

# 1. Cargo.toml ([workspace.package] version = "...")
$cargoPath = Join-Path $projectRoot 'Cargo.toml'
$cargoText = [IO.File]::ReadAllText($cargoPath)
$cargoUpdated = [regex]::Replace($cargoText, '(?m)^(\s*version\s*=\s*")[^"]+(")', "`${1}$Version`${2}", 1)
[IO.File]::WriteAllText($cargoPath, $cargoUpdated, $utf8)

# 2. extension/manifest.json & antigravity-plugin/plugin.json
foreach ($relJson in @('extension\manifest.json', 'antigravity-plugin\plugin.json')) {
    $jp = Join-Path $projectRoot $relJson
    if (Test-Path -LiteralPath $jp) {
        $jt = [IO.File]::ReadAllText($jp)
        $ju = [regex]::Replace($jt, '(?m)^(\s*"version"\s*:\s*")[^"]+(")', "`${1}$Version`${2}", 1)
        [IO.File]::WriteAllText($jp, $ju, $utf8)
    }
}

# 3. Sync .agent/{assets,rules,agents,skills} + LICENSE -> antigravity-plugin/
foreach ($sub in @('assets\logo.svg', 'rules\AGENTS.md', 'agents\computer-operator.md', 'skills\agy-computer-use\SKILL.md')) {
    $src = Join-Path $projectRoot (".agent\$sub")
    $dst = Join-Path $projectRoot ("antigravity-plugin\$sub")
    if (Test-Path -LiteralPath $src) {
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($dst)) | Out-Null
        Copy-Item -Force -LiteralPath $src -Destination $dst
    }
}
$rootLicense = Join-Path $projectRoot 'LICENSE'
if (Test-Path -LiteralPath $rootLicense) {
    Copy-Item -Force -LiteralPath $rootLicense -Destination (Join-Path $projectRoot 'antigravity-plugin\LICENSE')
}

# 4. Release badge SVG & README.md version banner
$badgePath = Join-Path $projectRoot 'docs\assets\badges\release-rust.svg'
if (Test-Path -LiteralPath $badgePath) {
    $badgeSvg = [IO.File]::ReadAllText($badgePath)
    $badgeSvg = [regex]::Replace($badgeSvg, 'v\d+\.\d+\.\d+([0-9A-Za-z.-]*)\s+Pure Rust', "v$Version Pure Rust")
    [IO.File]::WriteAllText($badgePath, $badgeSvg, $utf8)
}

$readmePath = Join-Path $projectRoot 'README.md'
if (Test-Path -LiteralPath $readmePath) {
    $readmeText = [IO.File]::ReadAllText($readmePath)
    $readmeText = [regex]::Replace($readmeText, 'v\d+\.\d+\.\d+([0-9A-Za-z.-]*)\s+Pure Rust', "v$Version Pure Rust")
    [IO.File]::WriteAllText($readmePath, $readmeText, $utf8)
}

Write-Host "[OK] Synchronized version v$Version across Cargo.toml, extension/manifest.json, antigravity-plugin/, badge SVG, and README.md."

if ($CommitAndTag) {
    Push-Location -LiteralPath $projectRoot
    try {
        & git add Cargo.toml extension/manifest.json antigravity-plugin docs/assets/badges/release-rust.svg README.md
        & git commit -m "chore(release): phát hành phiên bản v$Version"
        if ($LASTEXITCODE -ne 0) { throw 'git commit failed.' }
        & git tag -a "v$Version" -m "Phát hành AGY Computer Use v$Version"
        if ($LASTEXITCODE -ne 0) { throw 'git tag failed.' }
        Write-Host "[OK] Created commit and git tag v$Version."
        if ($Push) {
            & git push origin main --follow-tags
            if ($LASTEXITCODE -ne 0) { throw 'git push failed.' }
            Write-Host "[OK] Pushed main and v$Version to GitHub (GitHub Actions will automatically build Setup.exe + ZIP & publish the Release)."
        } else {
            Write-Host "Next step to publish automatically via GitHub Actions: git push origin main --follow-tags"
        }
    } finally {
        Pop-Location
    }
} else {
    Write-Host "To release on GitHub: commit changes, then run: git tag v$Version ; git push origin main --tags"
}
