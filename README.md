# PairTern

English · [简体中文](README.zh-CN.md)

PairTern is a Windows-first tool for solo developers building a workflow where one AI assistant executes a bounded task in a linked Git worktree and another independently reviews it in the original conversation.

Extract the Windows ZIP to try the offline simulation. You do not need Rust or a PairTern source build.

**Live collaboration requires Codex and Google Antigravity CLI (agy).** PairTern invokes `agy.exe`. Having the Antigravity desktop app, Antigravity IDE, or Gemini CLI (`gemini`) alone does not establish that `agy.exe` is available. See [Google’s installation guide](https://antigravity.google/docs/getting-started/?tab=cli).

## Try the ZIP

Double-click **Start-PairTern.cmd** in the extracted folder. Choose 1 for the offline demo, then 2 for the dashboard. Use 3 or 4 for setup in Chinese or English. Q exits. The executable itself expects a command in a terminal.

Extract to a new writable folder. Keep `pairtern.exe` and `ptern.cmd` together and open ordinary PowerShell there.

~~~powershell
.\pairtern.exe --help
.\pairtern.exe simulate flawed
.\ptern.cmd pending --summary
~~~

The simulation creates `.pairtern` here. The reviewer catches the error (`rejected`), the workflow finishes (`completed`), and a fresh folder has zero pending runs.

For separate storage, create a writable private folder first. Use the same root for both operations, for example `& 'D:\PairTern Tools\pairtern.exe' --store-root 'D:\Private Runs' simulate flawed` and `& 'D:\PairTern Tools\pairtern.exe' --store-root 'D:\Private Runs' pending --summary`.

## Before live collaboration

Use `.\pairtern.exe setup --lang en` for English or `--lang zh-CN` for Chinese. If either CLI is missing, setup lists what to install and how to try offline commands without saving a profile. You can keep or change previously selected programs.

Run `.\pairtern.exe setup` and follow the [setup guide](docs/live.md) to verify and select installations. PairTern records fingerprints and the required version. Use the same command after upgrades. Check local results with `.\pairtern.exe handoff doctor`. **Live dispatch is paused because no AGY release has verified safety compatibility.** Setup grants no spending authority. Only the user may manage accounts and authorize new spending in official channels.

## Offline handoff

Use the CLI for a rule-based simulation. To supply your own review decision, use the [Rust handoff API](docs/handoff.md) with the in-process mock host.

Try the full handoff on Windows x64 with a built-in leap-year task. A simulated worker delivers a result, an independent rule-based reviewer checks it, and PairTern saves the decision before recording an acknowledgment (ACK). The simulation runs locally without an AI account.

## From source: try a flawed delivery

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
