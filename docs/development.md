# Windows development

English · [简体中文](development.zh-CN.md)

## Prerequisites

Use Windows x64, Rust 1.101.0 with the MSVC toolchain, Visual Studio C++ Build Tools, and a compatible Windows SDK. The project uses Rust 2024. The toolchain file pins Rust and requests rustfmt and Clippy. The lockfile currently lists no third-party dependencies.

If you use multiple Rust installations, open a terminal configured for this project before launching your editor or Cargo. Set `RUSTUP_HOME`, `CARGO_HOME`, and `CARGO_TARGET_DIR` for that session and put the selected Cargo bin directory first on `PATH`. Otherwise rustup may download the pinned toolchain into your default installation. Keep personal paths out of version control.

## Verify the environment

Run these checks from the repository root in PowerShell. Confirm the paths and active toolchain before building.

```powershell
Get-Command rustup, rustc, cargo | Select-Object Name, Source
rustup show home
rustup show active-toolchain
rustup which rustc
rustup which cargo
```

## Build and check

With the toolchain and components installed, run each command offline. Stop if a command fails.

```powershell
cargo build --frozen
cargo fmt --all -- --check
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen
```

The executable is `debug\pairtern.exe` under the Cargo target directory, which defaults to `target` in the repository. At W01 the empty program exits immediately and the test harness runs zero tests.

## Local data

Use synthetic examples and test fixtures. Keep binaries, credentials, subscription settings, local configuration, session logs, and material from other repositories out of version control.
