# PairTern

English · [简体中文](README.zh-CN.md)

PairTern is a Windows-first tool for solo developers building a workflow where one AI assistant does the work and another independently reviews it in the original conversation.

## Live development on Windows

Follow the [Windows setup guide](docs/live.md) and run `pairtern handoff doctor`. Use `handoff worktree` to let Gemini edit files and run tests in an existing linked Git worktree. Use `handoff develop` or `handoff bundle` for proposals only. Review the delivery in the original Codex conversation. PairTern does not merge or commit changes.

## Offline handoff

Use the CLI for a rule-based simulation. To supply your own review decision, use the [Rust handoff API](docs/handoff.md) with the in-process mock host.

Try the full handoff on Windows x64 with a built-in leap-year task. A simulated worker delivers a result, an independent rule-based reviewer checks it, and PairTern saves the decision before recording an acknowledgment (ACK). The simulation runs locally without an AI account.

## Try a flawed delivery

Install [Rust and the Windows build tools](docs/development.md), then run these commands in PowerShell from the repository root. The first build may download dependencies. Each simulation creates a new run under `.pairtern/` in the current directory. To keep sample data outside the checkout, use the [temporary workspace walkthrough](docs/development.md#try-a-temporary-workspace).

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

`status`, `pending`, and `--help` are read-only. See the [simulation guide](docs/simulation.md) for the files written by `simulate`, the [protocol](docs/protocol.md) for record formats, and the [development guide](docs/development.md) for builds and tests.

Distribution and licensing are still undecided.
