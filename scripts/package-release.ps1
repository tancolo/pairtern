#requires -Version 7.2
[CmdletBinding()]
param([Parameter(Mandatory)][string] $Executable)

# Local packaging only. This script has no publishing credentials or network commands.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
Push-Location $root
try {
    $raw = cargo metadata --locked --no-deps --format-version 1 --offline
    if ($LASTEXITCODE) { throw 'Could not read package metadata' }
    $packages = @(($raw | ConvertFrom-Json).packages | Where-Object name -eq 'pairtern')
    if ($packages.Count -ne 1) { throw 'Expected one pairtern package' }
    $version = $packages[0].version
    if ($version -notmatch '^\d+\.\d+\.\d+(-[a-zA-Z0-9.-]+)?$') { throw 'Unsupported release version' }
    $tag = "v$version"
    $sections = (Get-Content -Raw -Encoding utf8 CHANGELOG.md) -split '(?m)^## '
    $notes = @($sections | Where-Object { $_ -match ('^\[' + [regex]::Escape($version) + '\](?:\s|$)') })
    if ($notes.Count -ne 1) { throw "Expected exactly one CHANGELOG entry for $tag" }
    $body = ($notes[0] -replace '^[^\n]*\n?', '').Trim()
    if (!$body) { throw "Empty release notes for $tag" }

    $name = "pairtern-$tag-windows-x86_64-msvc"
    $dir = Join-Path $root "target/package-$([guid]::NewGuid().ToString('N'))"
    $stage = Join-Path $dir 'stage'
    $out = Join-Path $dir 'assets'
    $unpacked = Join-Path $dir 'unpacked smoke'
    New-Item -ItemType Directory -Path "$stage/docs", $out | Out-Null
    $include = @('ptern.cmd', 'README.md', 'README.zh-CN.md', 'CHANGELOG.md', 'rust-toolchain.toml')
    foreach ($guide in 'development','handoff','live','protocol','simulation','release') {
        $include += @("docs/$guide.md", "docs/$guide.zh-CN.md")
    }
    if (Test-Path -LiteralPath LICENSE -PathType Leaf) { $include += 'LICENSE' }
    else { Write-Warning 'LICENSE is missing. Local/Dry Run packaging only.' }
    foreach ($rel in $include) { Copy-Item -LiteralPath $rel -Destination "$stage/$rel" }
    Copy-Item -LiteralPath $Executable -Destination "$stage/pairtern.exe"
    $zip = Join-Path $out "$name.zip"
    Compress-Archive -Path "$stage/*" -DestinationPath $zip
    Expand-Archive -LiteralPath $zip -DestinationPath $unpacked
    $actual = @(Get-ChildItem $unpacked -File -Recurse -Force | ForEach-Object {
        [IO.Path]::GetRelativePath($unpacked, $_.FullName).Replace('\','/')
    })
    if (Compare-Object ($include + 'pairtern.exe') $actual) { throw 'Unexpected ZIP contents' }
    foreach ($rel in $actual) {
        if ((Get-FileHash "$stage/$rel").Hash -ne (Get-FileHash "$unpacked/$rel").Hash) {
            throw "ZIP file mismatch: $rel"
        }
    }
    Push-Location $unpacked
    try {
        & .\ptern.cmd --help | Out-Null
        if ($LASTEXITCODE) { throw 'ptern.cmd failed' }
        $report = & .\pairtern.exe simulate flawed
        if ($LASTEXITCODE -or $report -notcontains 'resolution: rejected' -or
            $report -notcontains 'state: completed') { throw 'Offline smoke test failed' }
        $pending = & .\pairtern.exe pending --summary
        if ($LASTEXITCODE -or ($pending | ConvertFrom-Json).total -ne 0) { throw 'Pending check failed' }
    } finally { Pop-Location }

    $hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    # The publication job verifies this Windows artifact with Linux sha256sum.
    [IO.File]::WriteAllText("$out/SHA256SUMS.txt", "$hash  $name.zip`n", [Text.Encoding]::ASCII)
    $body | Set-Content "$out/notes.md" -Encoding utf8NoBOM
    Write-Host "Verified $zip (SHA256 $hash)"
    if ($env:GITHUB_ACTIONS -eq 'true' -and $env:GITHUB_OUTPUT) {
        "tag=$tag","assets=$out","digest=$hash" | Add-Content $env:GITHUB_OUTPUT -Encoding utf8NoBOM
    }
} finally { Pop-Location }
