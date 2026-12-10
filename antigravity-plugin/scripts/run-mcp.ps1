# Zero-touch MCP stdio launcher for `agy plugin install https://github.com/Ducnguyen141224/agy-computer-use/tree/main/antigravity-plugin`.
# Ensures `%LOCALAPPDATA%\agy-computer-use\bin\agy-computer-use.exe` is downloaded & SHA-256 verified on first run
# (logging strictly to stderr so MCP JSON-RPC stdout stays 100% clean), then pipes stdio straight to the native binary.
$ErrorActionPreference = 'Stop'
$installRoot = if ($env:AGY_INSTALL_DIR) { $env:AGY_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'agy-computer-use' }
$exePath = Join-Path $installRoot 'bin\agy-computer-use.exe'

if (-not (Test-Path -LiteralPath $exePath)) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $tempStage = Join-Path ([IO.Path]::GetTempPath()) ('agy-mcp-boot-' + [Guid]::NewGuid().ToString('N'))
    try {
        [Console]::Error.WriteLine('[agy-computer-use] First run: downloading prebuilt Windows x64 binary from GitHub Releases...')
        [IO.Directory]::CreateDirectory($tempStage) | Out-Null
        $headers = @{
            'User-Agent' = 'agy-computer-use-plugin-bootstrap'
            'Accept'     = 'application/vnd.github+json'
        }
        $rel = Invoke-RestMethod -Uri 'https://api.github.com/repos/Ducnguyen141224/agy-computer-use/releases/latest' -Headers $headers -Method Get
        $zipAsset = $rel.assets | Where-Object { $_.name -eq 'agy-computer-use-windows-x64.zip' } | Select-Object -First 1
        if (-not $zipAsset) { throw 'Latest GitHub Release does not contain agy-computer-use-windows-x64.zip.' }
        $shaAsset = $rel.assets | Where-Object { $_.name -eq 'agy-computer-use-windows-x64.zip.sha256' } | Select-Object -First 1

        $zipFile = Join-Path $tempStage 'agy-computer-use-windows-x64.zip'
        Invoke-WebRequest -Uri $zipAsset.browser_download_url -OutFile $zipFile -UseBasicParsing | Out-Null

        if ($shaAsset) {
            $shaFile = Join-Path $tempStage 'agy-computer-use-windows-x64.zip.sha256'
            Invoke-WebRequest -Uri $shaAsset.browser_download_url -OutFile $shaFile -UseBasicParsing | Out-Null
            $expected = ([IO.File]::ReadAllText($shaFile).Trim() -split '\s+')[0].ToLowerInvariant()
            $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipFile).Hash.ToLowerInvariant()
            if ($expected -and ($expected -ne $actual)) {
                throw "SHA-256 checksum mismatch (expected $expected, got $actual)."
            }
        }

        [IO.Directory]::CreateDirectory($installRoot) | Out-Null
        Expand-Archive -LiteralPath $zipFile -DestinationPath $installRoot -Force
        & $exePath --setup-extension *> $null
    } finally {
        if (Test-Path -LiteralPath $tempStage) {
            Remove-Item -Recurse -Force -LiteralPath $tempStage -ErrorAction SilentlyContinue
        }
    }
}

& $exePath --mcp
exit $LASTEXITCODE
