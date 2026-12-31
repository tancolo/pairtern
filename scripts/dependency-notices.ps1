#requires -Version 7.2
# Run at the repository root. Emit the reviewed license choices for the full lockfile.
param([string] $OfflineConfig)
$ErrorActionPreference = 'Stop'
$options = @('--locked')
if ($OfflineConfig) { $options = @('--config', $OfflineConfig, '--frozen') }
$raw = cargo metadata --format-version 1 @options
if ($LASTEXITCODE) { throw 'Could not read locked dependencies' }
$metadata = $raw | ConvertFrom-Json
$deps = $metadata.packages | Where-Object id -ne $metadata.resolve.root | Sort-Object name, version -Culture en-US
$texts = [Collections.Generic.List[string]]::new()
$lines = foreach ($dep in $deps) {
    $files = switch -CaseSensitive ($dep.license) {
        'MIT' { if ($dep.name -eq 'generic-array') { 'LICENSE' } else { 'LICENSE-MIT' } }
        'MIT OR Apache-2.0' { 'LICENSE-MIT' }
        'MIT/Apache-2.0' { 'LICENSE-MIT' }
        'Unlicense OR MIT' { 'LICENSE-MIT' }
        '(MIT OR Apache-2.0) AND Unicode-3.0' { 'LICENSE-MIT', 'LICENSE-UNICODE' }
        default { throw "Review license for $($dep.name): $($dep.license)" }
    }
    $refs = foreach ($file in $files) {
        $path = Join-Path (Split-Path $dep.manifest_path) $file
        $body = [IO.File]::ReadAllText($path).Replace("`r`n", "`n").TrimEnd() -replace '(?m)[ \t]+$', ''
        if (!$body) { throw "Empty license for $($dep.name)" }
        if (!$texts.Contains($body)) { $texts.Add($body) }
        "[$($texts.IndexOf($body) + 1)]"
    }
    "$($dep.name) $($dep.version) | $($dep.license) | $($refs -join ' ')"
}
$sections = for ($i = 0; $i -lt $texts.Count; $i++) {
    "[$($i + 1)]`n$($texts[$i])"
}
@(
    'PairTern third-party notices'
    'All locked crates, including build and target-specific dependencies.'
    'We select MIT where alternatives are offered. Unicode-3.0 also applies to unicode-ident.'
    'Identical notices are printed once. Numbers refer to the texts below.'
    ''
    'Crate and version | Declared license | Included notices'
    $lines
    ''
    $sections -join "`n`n"
) -join "`n"
