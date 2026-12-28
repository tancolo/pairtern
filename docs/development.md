# Windows development

English · [简体中文](development.zh-CN.md) · [PairTern](../README.md)

## Toolchain

Use Windows x64, Visual Studio C++ Build Tools with MSVC, and a compatible Windows SDK. Install Rust through rustup. [rust-toolchain.toml](../rust-toolchain.toml) selects Rust 1.101.0, rustfmt, and Clippy. PairTern uses Rust 2024.

Run the commands below from the repository root in PowerShell. If you use several Rust installations, select the intended Cargo bin directory on `PATH` and set `RUSTUP_HOME`, `CARGO_HOME`, and `CARGO_TARGET_DIR` for this session first. Rustup may download missing components on first use.

```powershell
Get-Command rustup, rustc, cargo | Select-Object Name, Source
rustup show home
rustup show active-toolchain
rustup which rustc
rustup which cargo
```

Check that the active toolchain is `1.101.0-x86_64-pc-windows-msvc` and the paths point to the intended installation.

## Prepare dependencies

The library uses `serde` with derive support and `serde_json` for the [v1 protocol](protocol.md). The simulation uses `sha2` to compute SHA-256 digests for the task input and the exact bytes of the delivery artifact. These checks detect content changes but do not authenticate the sender. [Cargo.lock](../Cargo.lock) pins the dependency graph. With network access, populate the cache before the first offline build or after the lockfile changes.

```powershell
cargo fetch --locked
```

For an offline machine, provide a populated Cargo cache or configure a local dependency source first. Keep using the same Cargo home. The `--frozen` checks below prohibit network access and lockfile changes.

## Build and test

Stop at the first failure. Run both profiles to check the optimized binary as well as the debug build.

```powershell
cargo fmt --all -- --check
cargo build --frozen
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen
cargo build --release --frozen
cargo clippy --release --frozen --all-targets -- -D warnings
cargo test --release --frozen
```

Each profile runs **82 tests** (5 unit tests and 22 protocol, 25 simulation and 30 handoff integration tests). Run `cargo test --frozen --test handoff` for the [handoff API](handoff.md) alone. These tests cover competing claims, receipt conflicts, interrupted runs and changes before ACK. They use isolated workspaces and require no AI account.

## Use both command names

Cargo builds `debug\pairtern.exe` and `release\pairtern.exe` under the target directory. The following example uses the default target directory or `CARGO_TARGET_DIR`. If you set a custom output path in Cargo configuration, adjust `$release` accordingly.

After the release build, copy [ptern.cmd](../ptern.cmd) beside the executable and add that directory to the current PowerShell session’s `PATH`. This refreshes the launcher in the build directory and leaves the system `PATH` unchanged.

```powershell
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
$release = (Resolve-Path (Join-Path $target 'release')).Path
Copy-Item -LiteralPath .\ptern.cmd -Destination $release
$env:Path = "$release;$env:Path"
pairtern --help
ptern pending
$LASTEXITCODE
```

In an empty workspace, expect `No pending runs.` and exit code `0`. To inspect an existing run, switch to its workspace and run `ptern status run-001` with the actual run ID. Both command names read `.pairtern/runs/` relative to the working directory.

## Try a temporary workspace

After the setup above, run this example in the same PowerShell session. It creates a separate directory, returns to your original location, and prints the directory path so you can inspect the records.

```powershell
$demo = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid().ToString()))
Push-Location -LiteralPath $demo.FullName
try {
    ptern simulate correct
    ptern simulate flawed
    ptern simulate failure
    ptern pending
    ptern simulate flawed --stop-after resolution
    ptern pending
} finally {
    Pop-Location
}
$demo.FullName
```

The first `pending` prints `No pending runs.` All three outcomes have been handled. The second lists one `ack_pending` run with a saved `rejected` decision. To inspect it, return to the demo directory with `Set-Location -LiteralPath $demo.FullName` and use `ptern status <RUN_ID>` with the ID from `pending`.

Among CLI commands, only `simulate` writes local data. It saves protocol records in `.pairtern/runs/<run_id>/` and the result or failure evidence in `.pairtern/artifacts/<run_id>/result.json`. The demo directory remains until you remove it. See the [simulation guide](simulation.md) for all three stopping points.

## CLI exit codes

| Exit code | Meaning |
| --- | --- |
| `0` | Help or query succeeded, or the simulation completed or stopped as requested, including `rejected` and `failure_explained` |
| `1` | Missing run, inconsistent records, integrity check failure, or I/O error |
| `2` | Invalid arguments, command, or run ID |

## Local data

Use synthetic fixtures. Keep binaries, local records, credentials, subscription settings, private paths, session logs, and other repositories’ data out of version control.
