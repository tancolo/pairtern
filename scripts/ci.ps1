#requires -Version 7.2
[CmdletBinding()]
param(
    [string] $OfflineConfig,
    [switch] $Package
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows -or [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
    throw 'PairTern CI requires Windows x64.'
}
function Invoke-CargoCheck([string[]] $CargoArgs) {
    Write-Host "cargo $CargoArgs"
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo $CargoArgs failed ($LASTEXITCODE)" }
}

$oldTarget = $env:CARGO_TARGET_DIR
$oldFormatter = $env:PAIRTERN_RUSTFMT
$oldFlags = $env:CARGO_ENCODED_RUSTFLAGS
Push-Location (Split-Path $PSScriptRoot)
try {
    $env:CARGO_TARGET_DIR = Join-Path $PWD 'target/b1-ci'
    $manifest = Get-Content -Raw rust-toolchain.toml
    if ($manifest -notmatch '(?m)^channel\s*=\s*"(\d+\.\d+\.\d+)"') { throw 'Expected a pinned Rust version' }
    $version = $Matches[1]
    $info = rustc -vV
    if ($LASTEXITCODE -or $info -notcontains "release: $version" -or
        $info -notcontains 'host: x86_64-pc-windows-msvc') { throw "Expected Rust $version MSVC x64" }
    Write-Host ($info -join [Environment]::NewLine)
    $env:PAIRTERN_RUSTFMT = rustup which rustfmt
    if ($LASTEXITCODE -or !(Test-Path -LiteralPath $env:PAIRTERN_RUSTFMT -PathType Leaf)) { throw 'Missing rustfmt' }
    $deps = @('--locked')
    if ($OfflineConfig) {
        $deps = @('--config', (Resolve-Path -LiteralPath $OfflineConfig).Path, '--frozen')
    }
    Invoke-CargoCheck @('fmt', '--all', '--', '--check')
    foreach ($profile in 'debug', 'release') {
        $options = $deps
        if ($profile -eq 'release') {
            # Explicit target keeps CRT flags off host build scripts and proc macros.
            $target = 'x86_64-pc-windows-msvc'
            $options += @('--release', '--target', $target)
            $flags = if ($oldFlags) { $oldFlags -split [char]31 }
                     elseif ($env:RUSTFLAGS) { $env:RUSTFLAGS.Trim() -split '\s+' }
            if ($flags -match '-crt-static') { throw 'Release requires static CRT. Remove -crt-static.' }
            $env:CARGO_ENCODED_RUSTFLAGS = (@($flags | Where-Object { $_ }) + '-Ctarget-feature=+crt-static') -join [char]31
        }
        Invoke-CargoCheck (@('build') + $options)
        if ($profile -eq 'release') {
            $exe = Join-Path $env:CARGO_TARGET_DIR "$target/release/pairtern.exe"
            & "$PSScriptRoot/check-windows-dependencies.ps1" -Executable $exe
        }
        Invoke-CargoCheck (@('clippy') + $options + @('--all-targets', '--', '-D', 'warnings'))
        Invoke-CargoCheck (@('test') + $options + @('--no-fail-fast'))
    }
    & $exe --help
    if ($LASTEXITCODE) { throw 'CLI smoke test failed' }
    if ($Package) {
        & "$PSScriptRoot/package-release.ps1" -Executable $exe -OfflineConfig $OfflineConfig
    }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $oldFlags
    $env:CARGO_TARGET_DIR = $oldTarget
    $env:PAIRTERN_RUSTFMT = $oldFormatter
    Pop-Location
}
