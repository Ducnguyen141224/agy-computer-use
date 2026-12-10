<#
.SYNOPSIS
    Synchronizes a new SemVer release version across Cargo.toml, extension/manifest.json, badge SVG, and README.md.
.EXAMPLE
    .\scripts\bump-version.ps1 -Version 1.4.1
    .\scripts\bump-version.ps1 -Version 1.4.1 -CommitAndTag -Push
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

# 2. extension/manifest.json
$extManifestPath = Join-Path $projectRoot 'extension\manifest.json'
$extText = [IO.File]::ReadAllText($extManifestPath)
$extUpdated = [regex]::Replace($extText, '(?m)^(\s*"version"\s*:\s*")[^"]+(")', "`${1}$Version`${2}", 1)
[IO.File]::WriteAllText($extManifestPath, $extUpdated, $utf8)

# 3. Release badge SVG
$badgePath = Join-Path $projectRoot 'docs\assets\badges\release-rust.svg'
if (Test-Path -LiteralPath $badgePath) {
    $badgeSvg = [IO.File]::ReadAllText($badgePath)
    $badgeSvg = [regex]::Replace($badgeSvg, 'v\d+\.\d+\.\d+([0-9A-Za-z.-]*)\s+Pure Rust', "v$Version Pure Rust")
    [IO.File]::WriteAllText($badgePath, $badgeSvg, $utf8)
}

# 4. README.md version banner
$readmePath = Join-Path $projectRoot 'README.md'
if (Test-Path -LiteralPath $readmePath) {
    $readmeText = [IO.File]::ReadAllText($readmePath)
    $readmeText = [regex]::Replace($readmeText, 'v\d+\.\d+\.\d+([0-9A-Za-z.-]*)\s+Pure Rust', "v$Version Pure Rust")
    [IO.File]::WriteAllText($readmePath, $readmeText, $utf8)
}

Write-Host "[OK] Synchronized version v$Version across Cargo.toml, extension/manifest.json, badge SVG, and README.md."

if ($CommitAndTag) {
    Push-Location -LiteralPath $projectRoot
    try {
        & git add Cargo.toml extension/manifest.json docs/assets/badges/release-rust.svg README.md
        & git commit -m "chore(release): phát hành phiên bản v$Version"
        if ($LASTEXITCODE -ne 0) { throw 'git commit failed.' }
        & git tag -a "v$Version" -m "Release v$Version"
        if ($LASTEXITCODE -ne 0) { throw 'git tag failed.' }
        Write-Host "[OK] Created commit and git tag v$Version."
        if ($Push) {
            & git push origin main --follow-tags
            if ($LASTEXITCODE -ne 0) { throw 'git push failed.' }
            Write-Host "[OK] Pushed main and v$Version to GitHub (GitHub Actions will automatically build & publish the Release)."
        } else {
            Write-Host "Next step to publish automatically via GitHub Actions: git push origin main --follow-tags"
        }
    } finally {
        Pop-Location
    }
} else {
    Write-Host "To release on GitHub: commit changes, then run: git tag v$Version ; git push origin main --tags"
}
