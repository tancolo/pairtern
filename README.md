# PairTern

English · [简体中文](README.zh-CN.md)

PairTern is a Windows-first tool for solo developers building a workflow where one AI assistant executes a bounded task in a linked Git worktree and another independently reviews it in the original conversation.

## Windows Quickstart (M3.8-B)

See the full [Windows live & worktree Quickstart](docs/live.md) and [Windows development guide](docs/development.md). The end-to-end live workflow follows these steps:

1. **Developer shell & Windows build**: open a Windows x64 MSVC Developer PowerShell (`Get-Command rustc.exe, link.exe`, matching `LIB`/`INCLUDE`), verify formatting, and build debug and release with `cargo build --frozen` / `cargo build --release --frozen` (add `--config .local/offline.toml` when using a prepared offline vendor directory).
2. **CLI & profile upgrade (account-independent)**: run `pairtern handoff doctor --print-profile` to inspect candidate paths and SHA-512/SHA-256 hashes without auto-trusting, saving `live.json`, or executing unknown programs. Independently verify installers, signatures, and `agy --version`, then save `%USERPROFILE%\.pairtern-live\live.json` with `agy`, `agy_sha512`, user-confirmed `agy_version` (existing profiles without `agy_version` default to `1.6.5`), `codex`, and `codex_sha256` (no credentials or `account_sha256`; legacy `account_sha256` is ignored). Run `pairtern handoff doctor` — it checks pins, isolation, and version only and never queries login, account, usage, quota, or available models.
3. **Clean linked tree & stable private root**: create a clean, dedicated linked Git worktree (`git worktree add ...`) disjoint from your private store directory. Pass `--store-root <PRIVATE_DIR>` across commands (or omit it to keep the legacy `cwd` default). Trusted project `AGENTS.md`/`GEMINI.md` files work inside the linked worktree while hooks, `.gemini`/`.agent`/`.agents`, and ancestor risks are blocked; proposal mode stays minimal.
4. **One asynchronous bounded dispatch & recovery without polling**: launch one asynchronous `pairtern --store-root <DIR> handoff worktree` turn via `Start-Process -WindowStyle Hidden -PassThru` with a UTF-8 no-BOM unique input file and private stdout/stderr logs (P0-A/P0-B: no account/login/quota/model queries, no retries, no auto-confirm, `useG1Credits: false`, conflicting payment/approval controls rejected fail-closed; Git-ignored build outputs under unchanged rules are skipped without counting as delivery while rule drift fails closed). Do not poll in a loop — wait for the fixed identifier notification on the same thread, or recover with `pending --summary` -> `pending --json` -> `handoff inspect <RUN_ID>`.
5. **Claim once, inspect evidence or failure details, review independently, finish/ACK**: claim exclusively once (`handoff claim <RUN_ID>`), read `handoff evidence <RUN_ID>` (`pairtern.worktree.summary.v2` carries bounded redacted native facts with `independent_proof: false` and `claims_final_verification: false`; failed runs include bounded `failure_details` behind claim/evidence), inspect the worktree diff and run your own trusted build/tests, submit your decision via `handoff finish <RUN_ID>` (confirm `ack_status: "recorded"`), and integrate reviewed worktree changes separately with explicit human authorization. PairTern never merges, commits, or switches branches.

## Offline handoff

Use the CLI for a rule-based simulation. To supply your own review decision, use the [Rust handoff API](docs/handoff.md) with the in-process mock host.

Try the full handoff on Windows x64 with a built-in leap-year task. A simulated worker delivers a result, an independent rule-based reviewer checks it, and PairTern saves the decision before recording an acknowledgment (ACK). The simulation runs locally without an AI account.

## Try a flawed delivery

Install [Rust and the Windows build tools](docs/development.md), then run these commands in PowerShell from the repository root. Each simulation creates a new run under `.pairtern/` in the current directory (or under `--store-root <DIR>`). To keep sample data outside the checkout, use the [temporary workspace walkthrough](docs/development.md#try-a-temporary-workspace).

```powershell
cargo run --locked -- simulate flawed
cargo run --locked -- pending
```

The worker reports success after testing only 2023 and 2024. The reviewer catches two wrong answers for 1900 and 2100 and flags missing coverage for 1900, 2000, and 2100.

```text
delivery_outcome: success
resolution: rejected
state: completed
```

Why does `pending` print `No pending runs.` in a fresh workspace? **Completed means the result was handled.** Read `resolution` to see whether the reviewer accepted it.

## Compare the three scenarios

After [setting up both commands](docs/development.md#use-both-command-names), use either `pairtern` or its Windows shortcut `ptern`.

| Command | Simulated delivery | Resolution |
| --- | --- | --- |
| `ptern simulate correct` | All five years are correct and tested | `accepted` |
| `ptern simulate flawed` | The worker misses the century rule | `rejected` |
| `ptern simulate failure` | Compilation fails before a candidate is produced | `failure_explained` |

## Inspect an unfinished run

```powershell
ptern simulate flawed --stop-after resolution
ptern pending
```

Look for `ack_pending`. The decision is already saved, so only the acknowledgment needs checking. Use `ptern status <RUN_ID>` with the printed run ID to inspect it. You can also stop after `delivery` or `claim`. Each simulation starts a separate run. There is no automatic resume.

`status`, `pending`, `monitor-snapshot`, `monitor`, `monitor --no-open`, `monitor --cli`, and `--help` are read-only. See the [monitor guide](docs/monitor.md) (and [Chinese monitor guide](docs/monitor.zh-CN.md)) for the compact single-screen IPv4 loopback Local Web dashboard (`pairtern [--store-root <DIR>] monitor [--no-open]`) with 5-stage progress tracking and read-only `/api/detail` previews, double-click launcher template (`Open-Monitor.example.cmd`), vendor-neutral offline snapshot (`monitor-snapshot`), and 2-second terminal view (`monitor --cli`), the [simulation guide](docs/simulation.md) for the files written by `simulate`, the [protocol](docs/protocol.md) for record formats, the [live & worktree guide](docs/live.md) for real Windows handoffs, and the [development guide](docs/development.md) for builds and tests.

See [Windows CI and release rehearsals](docs/release.md).

## License

PairTern is distributed under the [MIT License](LICENSE). Copyright (c) 2026 tancolo.

See [third-party notices](THIRD-PARTY-NOTICES.txt) for Rust dependencies. The Windows ZIP also includes the Rust standard library notices in `COPYRIGHT-library.html`. Keep these files with redistributed binaries. External AI CLIs are installed separately and remain subject to their own terms.
