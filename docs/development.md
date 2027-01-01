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

The library uses `serde` with derive support and `serde_json` for the [v1 protocol](protocol.md). The simulation uses `sha2` to compute SHA-256 digests for the task input and the exact bytes of the delivery artifact. These checks detect content changes but do not authenticate the sender. `Cargo.lock` pins the dependency graph. With network access, populate the cache before the first offline build or after the lockfile changes.

```powershell
cargo fetch --locked
```

For an offline machine, provide a populated Cargo cache or configure a local dependency source first. Keep using the same Cargo home. The `--frozen` checks below prohibit network access and lockfile changes.

## Build and test

Stop at the first failure. Run both profiles to check the optimized binary as well as the debug build.

```powershell
$env:PAIRTERN_RUSTFMT = (rustup which rustfmt)
cargo fmt --all -- --check
cargo build --frozen
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen
cargo build --release --frozen
cargo clippy --release --frozen --all-targets -- -D warnings
cargo test --release --frozen
```

When using a locally vendored offline configuration (such as `.local/offline.toml` and `.local/vendor`), pass `--config .local/offline.toml` to every `cargo build`, `cargo clippy`, and `cargo test` command above.

Run `cargo test --frozen --test m38b` for the M3.8-B offline account-independent profile, read-only Git worktree, observation facts, failure details, and CLI `--store-root` / `doctor --print-profile` tests, or `cargo test --frozen --test handoff` for the [handoff API](handoff.md) alone. All tests use offline fixtures with zero live CLI/model calls and zero external Git mutations.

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

## Offline format verification

`pairtern verify format` runs an offline Rust formatter adapter for one isolated Rust UTF-8 source passed on `stdin` and writes one JSON object to `stdout`. It never writes or applies source files.

### Environment trust

The host must pin a trusted `rustfmt` executable via `PAIRTERN_RUSTFMT` as an absolute path to a file and invoke the command in a trusted isolated working directory containing the host `rustfmt.toml`. Missing, empty, relative, or unavailable `PAIRTERN_RUSTFMT` values fail with exit code `1`. PairTern spawns `PAIRTERN_RUSTFMT` directly through `std::process::Command` with fixed flags (`--edition 2024 --color never`) using piped `stdin`/`stdout`/`stderr` and never uses a shell, network, or Git.

### JSON contract

Request on `stdin` (strictly named JSON object with exact string fields, in either key order with optional JSON whitespace; no paths or commands):

```json
{"source":"fn example() {}\n","sha256":"<64 lowercase hex SHA-256 of exact source bytes>"}
```

- `source`: nonempty UTF-8 Rust source string without NUL bytes.
- `sha256`: 64 lowercase hexadecimal character string matching the exact `source` bytes.
- Rejected with exit code `2` (empty `stdout`, safe `stderr`, before resolving or executing `rustfmt`): non-object JSON values (including positional arrays such as `["<source>","<sha256>"]` even with a matching hash), duplicate keys, unknown or missing fields, wrong value types, trailing data, and invalid JSON.

Response on `stdout` (exit code `0`):

```json
{"status":"clean","source":"fn example() {}\n","before":"<hex>","after":"<hex>"}
```

- `status`: `"clean"` when formatted output matches the input bytes, or `"fixed"` when formatting changed the source and passed fixed-point re-formatting verification.
- `before` and `after`: lowercase 64-character hex SHA-256 digests of the input and result bytes.

### Limits, exit codes, and review boundary

- `stdin` is bounded to 64 KiB; formatter `stdout` (256 KiB), `stderr` (64 KiB), and runtime (5 seconds per run, with kill and reap on timeout) are strictly bounded with concurrent pipe I/O to avoid pipe deadlocks.
- Exit codes: `0` on success, `2` on invalid usage, malformed or non-object JSON, schema/type/duplicate-key errors, hash mismatch, or input limits (failing closed before resolving or spawning `PAIRTERN_RUSTFMT`), `1` on environment, tool, timeout, parse, fixed-point, or I/O failure. Failure `stdout` is empty and `stderr` is short and safe, never echoing source text or input fields.
- Review boundary: `verify format` only checks or produces a candidate source string. Scope checks, snapshots, human review, applying changes, and final build/test runs remain external. Run `cargo test --frozen --test formatting` with `PAIRTERN_RUSTFMT` set by the test harness to exercise the integration suite.

## Offline AGY execution assessment

`pairtern::execution` provides a pure offline Rust library module (`assess`, `CapturedTurn`, and `prepare_success_notification_intent`) for verifying host-collected AGY execution evidence and preparing an in-memory `NotificationIntentRecord` for validated success runs. Run `cargo test --frozen --test execution` to exercise its integration suite.

### Caller trust boundaries

The trusted host is responsible for collecting and supplying exact, independent execution facts in `Evidence`:

- Expected `task` and `origin`, plus pinned AGY `session` (canonical lowercase non-nil UUID validated via `SessionUuid`), `model`, and `cwd`.
- Captured AGY NDJSON stream (`init` with exact `model`, `cwd`, and `permission_mode == "request-review"`, zero or more `step_update`, and one terminal `result` with `status == "SUCCESS"` and a nonblank string `response`), without enumerating provider tool names, tasks, or languages.
- Observed host process facts (`exit_code`, `timed_out`, `cancelled`, `stderr_anomaly`), approved exact safe repo-relative slash path scope (`allowed`), observed changed paths (`changed`), and independent check names and exit codes (`required`, `checks`).

PairTern verifies these bindings, path safety/scope, independent check results, and NDJSON lifecycle integrity purely offline. It never infers check or scope evidence from model text or shell output, allows repaired intermediate command failures when independent host checks pass, and never echoes model content in errors.

### Limitations

- `assess(...) -> Ok(())` means **only** that the execution is ready for independent review. It does not approve, merge, or auto-apply changes.
- `prepare_success_notification_intent(...)` validates `RunRecord`, `DeliveryRecord` (`DeliveryOutcome::Success` only), `HostContext` origin binding, and `Evidence`, and constructs an in-memory `NotificationIntentRecord` via `NotificationIntentRecord::new`. It performs no disk persistence, queuing, or host notification dispatch.
- Native permission enforcement, sandboxing, command execution, and proposal-only live CLI behavior remain with the CLI and trusted host. No shell, filesystem, network, or Git I/O occurs inside `pairtern::execution`.

## Opt-in one-turn AGY worktree capture (Windows)

**Compatibility gate** — No release currently has sufficient evidence for approvals, spending controls and event semantics. The flow below is for reference. Direct capture also returns `provider_compatibility_unverified` before launching the provider.

`pairtern::native::capture_agy(exe, sha512, cwd, prompt, timeout_secs)` provides an explicit, opt-in Windows library execution path for a single AGY worktree turn. It is strictly separate from the unchanged proposal-only live CLI (`develop` and `doctor`), adds no CLI flags or binaries, and never queues jobs, auto-sends notifications, or invokes Git or network tools.

### Two-phase workflow

1. **Phase 1 — Capture (`pairtern::native::capture_agy`)**: The trusted host passes an already-approved absolute pinned `agy.exe` path, its 128-character lowercase SHA-512 digest, an approved existing absolute worktree `cwd`, one bounded nonblank prompt, and a timeout in `1..=2700` seconds. PairTern validates trusted paths (rejecting relative segments, symlinks, junctions, and reparse points), holds a read-only (`FILE_SHARE_READ`) file handle to `agy.exe` through launch after verifying its SHA-512 digest, and spawns directly without a shell using fixed model `gemini-4-neon-high`, `--no-server --sandbox --disable-slash-commands --settings <JSON> --model gemini-4-neon-high --print-timeout 0 --input-format stream-json --output-format stream-json`, workspace settings (`useG1Credits: false`, `modelProvider: ""`, `allowNonWorkspaceAccess: false`, `enableTerminalSandbox: true`, `disableSlashCommands: true`, `permissions.deny: ["read_url(*)","execute_url(*)","mcp(*)","download_url(*)"]`, with no approval bypass), a clean allowlisted environment (no ambient secret passthrough), and exactly one newline-delimited JSON user event on `stdin` followed by EOF. In worktree mode, broad stderr substring matching is removed; PairTern enforces bounded UTF-8 stdout/stderr pipe draining, timeouts, exit code `0`, structured stream errors, benign metadata counting (rejecting ambiguous control envelopes/fields), and shared H3 strict stream validation bound to the canonical non-nil session UUID from `init` (requiring exact `model`, exact `cwd`, `permission_mode == "request-review"`, and a nonblank string `result.response`).
2. **Phase 2 — Independent assessment, native facts, and read-only Git worktree verification (`pairtern::execution::CapturedTurn`, `pairtern::observation`, `pairtern::git_worktree`)**: After capture succeeds, `handoff worktree` cross-checks fixed read-only Git (`--no-optional-locks`, `-c core.fsmonitor=false`) identity/status against independent bounded filesystem snapshots, extracts bounded redacted native facts via `pairtern::observation::extract_native_observation` (no PowerShell splitting, no build/test classification, `claims_final_verification: false`), and binds the stream via `CapturedTurn::parse` and `assess`. Neither `capture_agy`, `observation`, nor `CapturedTurn` fabricates independent verification, approval, or queue receipts.

### Host responsibilities

- Verify the profile and safety controls first. Pin the absolute `agy.exe` path and lowercase SHA-512 and prepare an approved isolated worktree `cwd`. Never query accounts or quota, authorize spending on behalf of the user, or bypass native approvals. Stop if safety controls are uncertain. `capture_agy` does not load a profile, discover a workspace, or require `.git`.
- Collect real, independent post-capture `allowed` scope, observed `changed` paths, and `required`/`checks` exit codes, and perform external human or host review before applying or merging worktree edits.

### Limitations

- **Child-only cleanup**: On failure, stderr anomaly, or timeout, PairTern kills and reaps only the direct `agy.exe` child process. Without a Windows Job Object, detached or spawned descendant processes are not terminated by PairTern and can outlive the call; full process-tree isolation remains a host responsibility.
- **No auto-approval or auto-delivery**: Returning `Ok(ndjson)` from `capture_agy` or `Ok(intent)` from `CapturedTurn::prepare_success_notification_intent` never approves changes, updates Git, persists records, or dispatches notifications.
- **Safe error boundaries**: `capture_agy` returns short static error codes (`&'static str`) and `CapturedTurn` returns safe `ExecutionError` variants without echoing provider stdout/stderr, prompts, or model output.
