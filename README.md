# PairTern

English · [简体中文](README.zh-CN.md)

PairTern helps solo developers track work handed from one AI assistant to another for independent review. The goal is to approve a task once and get the review back in the original conversation.

**W02 · Local handoff protocol and read-only CLI**

On Windows x64, you can inspect a run, see which results still need review, and spot incomplete or corrupt records. AI integrations, task scheduling, and automatic handoff are still planned.

## Try it from source

With [Rust and the Windows build tools](docs/development.md) installed, run these commands in PowerShell from the repository root. The first build may download dependencies.

```powershell
cargo run --locked -- --help
cargo run --locked -- pending
```

In a fresh checkout, the second command prints `No pending runs.` and exits successfully. The CLI reads `.pairtern/runs/` in the current directory and leaves it untouched.

## Inspect a workspace

Once [the executable and launcher are on PATH](docs/development.md#use-both-command-names), open the workspace you want to inspect. Replace `run-001` with an existing run ID.

| Command | What it shows |
| --- | --- |
| `pairtern --help` | Usage and exit codes |
| `pairtern pending` | Incomplete and inconsistent runs, sorted by ID |
| `pairtern status run-001` | One run’s state, review decision, and acknowledgment |

`ptern` works as a shorter name for every command. The Windows launcher `ptern.cmd` passes arguments to `pairtern.exe` and returns its exit code.

## How handoffs work

The Rust library records each run, its delivery, an exclusive claim by the original thread, a decision, and an acknowledgment (ACK). Only the library writes records. The CLI cannot start tasks or claim results.

If a run shows `ack_pending`, the decision is already saved. Check the acknowledgment without repeating the review. A completed run can include a rejection or an explained failure.

[Protocol and run states](docs/protocol.md) · [Windows development guide](docs/development.md)

Distribution and licensing are still undecided.
