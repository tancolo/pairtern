# PairTern W03 Offline Simulation and Rule-Based Review Guide

## 1. Overview and Scope

PairTern W03 adds a deterministic, offline simulated delivery and independent rule-based review loop on top of the W02 v1 handoff protocol. The workspace continues to build a single Windows x64 binary (`pairtern.exe`), with `ptern.cmd` forwarding all arguments and exit codes unchanged.

**In scope (W03):**
- Local offline task simulation (`correct`, `flawed`, `failure`) using a fixed Gregorian leap year specification.
- Strict, independent rule-based review of persisted delivery artifacts (and dedicated failure explanation for failed executions).
- Exclusive artifact persistence under `.pairtern/artifacts/<run_id>/result.json` alongside W02 protocol records under `.pairtern/runs/<run_id>/`.
- SHA-256 integrity digests (`sha256:<64 lowercase hex>`) for fixed task inputs and on-disk artifact bytes.
- Expected stage interruption via `--stop-after <delivery|claim|resolution>` to inspect intermediate states through `status` and `pending`.

**Out of scope (W03):**
- Real AI/LLM calls, networking, external commands or scripts, Git execution, job scheduling, real multi-agent sessions, automatic recovery, automatic rework/retry, user-facing fault injection flags, or generic `claim`/`recover` CLI commands.

## 2. CLI Commands and Arguments

Both `pairtern` and `ptern` (via the sibling `ptern.cmd` launcher) accept identical commands and produce identical behavior and exit codes:

- `pairtern --help` / `-h` / `help`: display CLI usage, command categories, store layout, and exit codes (read-only).
- `pairtern status <RUN_ID>`: inspect the derived protocol state for a single run (strictly read-only; never creates or modifies files or directories).
- `pairtern pending`: list all incomplete or inconsistent runs sorted by ID (strictly read-only; never creates or modifies files or directories).
- `pairtern simulate <correct|flawed|failure> [--stop-after <delivery|claim|resolution>]`: run one offline simulated delivery and review loop under the current working directory.

### Strict Argument Validation
- All arguments are validated completely before touching the filesystem.
- Unknown commands, missing or unknown scenarios, unknown or missing `--stop-after` stages, duplicate `--stop-after` options, extra arguments, arbitrary path flags, or non-UTF-8 arguments exit immediately with code `2` and perform **zero writes**.
- `simulate` never accepts an arbitrary target path; it writes strictly inside `.pairtern/` under the current working directory.
- `simulate` generates a unique, Windows-safe lowercase `run_id` and binds fixed identifiers (`task_id = task-gregorian-leap-year-v1`, `origin_thread_id = sim-origin-thread-1`, `message_id = msg-final-1`).
- Timestamps use valid UTC RFC 3339 timestamps (monotonic per stage, with a documented synthetic UTC fallback if the system clock is out of range, and an injectable synthetic clock for deterministic library tests).

## 3. Simulation Scenarios and Independent Rule-Based Review

All three scenarios execute against a fixed offline task: determine Gregorian leap years across the required evaluation set `[2023, 2024, 1900, 2000, 2100]` with full test coverage.

| Scenario | Simulated Execution | Delivery Outcome | Resolution Decision | Behavior |
| :--- | :--- | :--- | :--- | :--- |
| `correct` | Full Gregorian rule (`% 4 == 0 && % 100 != 0 \|\| % 400 == 0`), tested on `[2023, 2024, 1900, 2000, 2100]` | `success` | `accepted` | Passes independent rule check and test coverage verification |
| `flawed` | Divisible-by-4-only rule (`% 4 == 0`), tested only on `[2023, 2024]`, self-reports pass | `success` | `rejected` | Reviewer detects `1900` (`expected false actual true`), `2100` (`expected false actual true`), and untested century rule (`[1900, 2000, 2100]`) |
| `failure` | Simulated compile failure (`E0308`), no candidate artifact | `failure` | `failure_explained` | Skips success quality review and records structured failure explanation |

### Independence Guarantees of the Reviewer
- The reviewer reads only the persisted artifact from disk after verifying its SHA-256 digest and protocol bindings.
- The reviewer checks computed results and `tested_years` strictly against its own independent expected table (`2023:false, 2024:true, 1900:false, 2000:true, 2100:false`) and Gregorian formula.
- It **never** decides based on `scenario_label`, `self_reported_passed`, `run_id`, `message_id`, or `payload_digest`.
- It rejects missing required years, incorrect values, duplicate computed or tested years, extra conflicting results, tested years without computed results, and untested required/century years.
- Every resolution archives verifiable criteria, reason, and evidence in `resolution.json` (and prints summary metadata without leaking raw artifact payload contents).
- For `outcome = failure`, the workflow executes only failure explanation (`failure_explained`) and never runs success quality review.

## 4. Protocol States, Interruption Points, and Query Behavior

Every protocol record is written exclusively via W02 storage APIs (`create_run`, `record_delivery`, `claim_delivery`, `record_resolution`, `record_ack`) and inspected via `query_status` / `query_pending`.

| `--stop-after` | Persisted Records | Derived State (`correct` / `flawed`) | Derived State (`failure`) | In `pending`? | Notes |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `delivery` | `run`, `result.json`, `delivery` | `awaiting_review` | `awaiting_explanation` | Yes | Stops immediately after delivery |
| `claim` | + `claim` | `review_claimed` | `explanation_claimed` | Yes | Origin thread claimed delivery exclusively |
| `resolution` | + `resolution` | `ack_pending` | `ack_pending` | Yes | Preserves original decision (`accepted`, `rejected`, or `failure_explained`); prompts `verify ACK only; do not re-review` |
| *(omitted)* | + `ack` | `completed` | `completed` | **No** | Visible in `status <RUN_ID>`, excluded from `pending` |

### Ordering and Failure Guarantees
- Exclusive `create_run` reservation happens before simulated execution; the worker runs once and never retries.
- Persisted protocol records and `.pairtern/artifacts/<run_id>/result.json` are re-verified from disk before claim, before review/resolution, and again immediately before ACK.
- `resolution.json` must be persisted and verified on disk before `ack.json` is written; if writing `resolution.json` fails, ACK is strictly forbidden.
- If writing `ack.json` fails (or tampering is detected before ACK), `resolution.json` is preserved untouched, state remains `ack_pending`, and the run is never re-reviewed.
- `completed` and `ack` mean **handled only**; they do **not** imply `accepted`.

## 5. Exit Codes

| Exit Code | Meaning |
| :--- | :--- |
| `0` | Command succeeded with a healthy derived state, including normal `completed` runs (`accepted`, `rejected`, or `failure_explained`) and expected `--stop-after` pauses (`awaiting_review`, `awaiting_explanation`, `review_claimed`, `explanation_claimed`, `ack_pending`) |
| `1` | Real I/O error, run not found, `inconsistent` or corrupt record/artifact, SHA-256 digest mismatch/tampering, binding mismatch, unsafe path/alias/reparse point, or protocol violation (evidence preserved on disk; no silent recovery) |
| `2` | Invalid CLI usage, unknown/missing/duplicate/unsupported arguments, invalid UTF-8 arguments, or invalid `<RUN_ID>` (**zero writes**) |

## 6. File Layout and Artifact Schema

All files live locally under `<cwd>/.pairtern/`:

```text
.pairtern/
  runs/
    <run_id>/
      run.json
      delivery.json
      claim.json
      resolution.json
      ack.json
  artifacts/
    <run_id>/
      result.json
```

- `.pairtern/runs/<run_id>/*.json`: managed exclusively by W02 storage APIs (never written directly by W03 code).
- `.pairtern/artifacts/<run_id>/result.json`: strict JSON schema (`deny_unknown_fields`) written for both success and failure deliveries, binding `version`, `run_id`, `task_id`, `origin_thread_id`, `message_id`, `input_digest`, `outcome`, informational `scenario_label`, `produced_at`, and tagged `payload` (`success_candidate` or `execution_failure`).
- Artifact directories and `result.json` are created exclusively (temp file + `sync_all()` + atomic `hard_link`), never overwritten, and read back with a 1 MiB size bound (`MAX_ARTIFACT_BYTES`).
- Traversal enforces lowercase safe `RunId`, exact-case entry matching (rejecting case aliases such as `RESULT.JSON`), and rejects symlinks, NTFS directory junctions, and reparse points.

## 7. SHA-256 Digest Role, Safety Model, and Limitations

- **Role of SHA-256 digests**: `input_digest` hashes the canonical fixed task specification bytes, and `payload_digest` hashes the exact serialized bytes written to `.pairtern/artifacts/<run_id>/result.json` (formatted as `sha256:<64 lowercase hex>`). Re-hashing disk bytes before claim/review and before ACK detects missing, truncated, corrupted, or naively modified artifacts.
- **Not authentication**: SHA-256 digests are local integrity checks only. They are **not** cryptographic signatures, access control, or authentication against a privileged local adversary who can rewrite both protocol records and artifacts.
- **Trusted local filesystem assumption**: Like W02, W03 assumes a trusted single-user local Windows NTFS workspace. Standard path-based filesystem checks cannot eliminate OS-level TOCTOU races if another local process mutates directories concurrently.
- **Testability vs. CLI surface**: Internal Rust traits (`ProtocolBackend`, `StageHook`, `SimulationClock`) allow automated tests to cover write failures, collisions, and mid-workflow tampering without exposing any user-facing fault-injection flags or recovery subcommands on the CLI.
- **W03 boundaries**: No real AI invocation, network I/O, external process execution, Git automation, scheduling, or automatic recovery are implemented.
