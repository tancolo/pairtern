# PairTern W02 Protocol Specification (v1)

## 1. Overview and Scope

PairTern W02 defines the v1 handoff protocol, immutable local persistence, and read-only query CLI for a Windows x64 solo developer workflow. The workspace builds a single Rust 2024 Cargo package producing one binary: `pairtern.exe`.

**In scope (W02):**
- Typed v1 protocol records with strict schema validation (`version = 1`, unknown fields rejected).
- Immutable local persistence under `.pairtern/runs/<run_id>/` with explicit `base_path`, identifiers, and digests supplied by a trusted caller.
- Atomic exclusive creation, deduplication, binding validation, and Windows path/reparse-point safety.
- Read-only state derivation and CLI queries (`pairtern --help`, `pairtern status <RUN_ID>`, `pairtern pending`).

**Out of scope (W02):**
- W03 simulation, real AI calls, agent spawning, networking, automated recovery, scheduling, Git commands, fake authentication, hash computation, or automatic repair.

## 2. Deployment and Command Launcher

PairTern ships as a **single binary** (`pairtern.exe`) with **no second binary** and **no automatic installation**.

- The host separately supplies `ptern.cmd`, a lightweight Windows launcher that forwards all command-line arguments and the exit code directly to the sibling `pairtern.exe`.
- Place both `pairtern.exe` and `ptern.cmd` in the same directory on your `PATH`.
- Once on `PATH`, you may invoke the read-only CLI using either `pairtern` or `ptern` (for example, `pairtern pending` or `ptern status <RUN_ID>`).

## 3. Storage Layout and Filesystem Safety

Records are stored locally under `<base_path>/.pairtern/runs/<run_id>/` (the CLI uses the current working directory as `<base_path>` by default, or an explicit absolute private directory when `--store-root <DIR>` is passed; library APIs take `<base_path>` explicitly).

Each run directory holds up to five immutable JSON files:
1. `run.json`
2. `delivery.json`
3. `claim.json`
4. `resolution.json`
5. `ack.json`

### 3.1 Atomic Exclusive Persistence
- Existing record files are **never overwritten**.
- New records are written to a unique temporary file in the run directory, flushed via `sync_all()`, and committed atomically via `hard_link` so concurrent racers cannot overwrite each other and readers never observe partial writes from this process.
- I/O errors and partial/corrupt files on disk are handled conservatively; PairTern **never performs silent or automatic repair**.

### 3.2 Path and Windows Identifier Safety
To protect local storage on Windows NTFS, `RunId` and storage traversal enforce:
- Lowercase ASCII canonical `RunId` only (`[a-z0-9][a-z0-9._-]{0,127}`), preventing Windows case aliases (`Run-1` vs `run-1`).
- Rejection of path traversal (`.`, `..`, embedded `..`), absolute paths, drive prefixes, path separators (`/` and `\`), trailing dots or spaces, and NTFS alternate data streams (`:`).
- Rejection of Windows reserved device names and variants (`CON`, `PRN`, `AUX`, `NUL`, `CLOCK$`, `CONIN$`, `CONOUT$`, `COM0`–`COM9`, `LPT0`–`LPT9`), including suffixed forms such as `con.txt` or `nul.json`.
- Exact-case directory entry verification on `.pairtern`, `runs`, `<run_id>`, and the five canonical JSON filenames.
- Detection and rejection of symlinks, NTFS directory junctions, and all reparse points on the store base path, ancestor nodes under the store (`.pairtern`, `.pairtern/runs`, `<run_id>`), and leaf record files.
- Directory listing (`pending`) inspects metadata via `symlink_metadata` and **never follows links**.

### 3.3 Trusted Local Filesystem Assumptions
- W02 assumes a trusted single-user local NTFS workspace and a trusted in-process caller that supplies accurate identifiers and content digests (no cryptographic verification or authentication is performed by W02).
- Ancestor directories above `<base_path>` are owned and trusted by the OS/user; PairTern validates `<base_path>` itself and every node inside `.pairtern/`.
- Standard path-based Windows APIs cannot completely eliminate OS-level TOCTOU races if a malicious local actor mutates directories concurrently between metadata checks and file opens.

## 4. Protocol v1 Records and Invariants

Every record requires `version: 1`, strict JSON field matching (`deny_unknown_fields`), nonempty validated strings, and RFC 3339 timestamps. W02 allows a single authorized attempt and one logical final delivery per run.

### 4.1 `run.json` (`RunRecord`)
Immutable root binding created by `create_run`:
- `version` (`u32`, must be `1`)
- `run_id` (`RunId`, unique lowercase safe identifier)
- `task_id` (`TaskId`)
- `origin_thread_id` (`ThreadId`)
- `input_digest` (`Digest`)
- `created_at` (`Timestamp`, RFC 3339)

### 4.2 `delivery.json` (`DeliveryRecord`)
Final delivery recorded by `record_delivery`:
- `version`, `run_id`, `task_id`, `origin_thread_id`, `input_digest` (must match `run.json`)
- `message_id` (`MessageId`, stable per logical delivery)
- `outcome` (`"success"` | `"failure"`)
- `payload_digest` (`Digest`)
- `delivered_at` (`Timestamp`)

**Deduplication rules (keyed by `run_id + message_id`):**
- Identical replay (same `message_id` and identical evidence/fields) is **idempotent** (`DeliveryStatus::DuplicateIdempotent`) and leaves `delivery.json` unchanged.
- Same `message_id` with changed evidence (`outcome`, `payload_digest`, `delivered_at`, or run bindings) is rejected as a conflict (`ConflictingDuplicateDelivery`).
- A different `message_id` for the same run is rejected as a second logical result (`SecondLogicalDelivery`).
- No implicit replay is performed.

### 4.3 `claim.json` (`ClaimRecord`)
Exclusive handling claim recorded by `claim_delivery`:
- `version`, `run_id`, `task_id`, `origin_thread_id`, `message_id`, `delivery_outcome`, `payload_digest` (must match `run.json` and `delivery.json`)
- `claimed_at` (`Timestamp`)

**Claim rules:**
- Only the original `origin_thread_id` matching `run.json` may claim, and only with matching run, message, outcome, and `payload_digest`.
- Creation is atomic and exclusive (no exists-then-overwrite). Repeat claims are rejected even after restart or across concurrent threads/processes; under competing claims, exactly one claimant wins.

### 4.4 `resolution.json` (`ResolutionRecord`)
Immutable decision recorded by `record_resolution`:
- `version`, `run_id`, `task_id`, `origin_thread_id`, `message_id`, `delivery_outcome`, `payload_digest` (must match `run.json`, `delivery.json`, and `claim.json`)
- `decision` (`"accepted"` | `"rejected"` | `"failure_explained"`)
- `reason` (`NonEmptyText`)
- `evidence` (`NonEmptyText`)
- `resolved_at` (`Timestamp`)

**Resolution rules:**
- Allowed only after a matching `claim.json` by the origin thread.
- For `outcome = "success"`: only `accepted` or `rejected` is permitted.
- For `outcome = "failure"`: only `failure_explained` is permitted (`accepted` and `rejected` are rejected).
- `reason` and `evidence` must be nonempty and free of control characters.
- Must be persisted and synced before any ACK.

### 4.5 `ack.json` (`AckRecord`)
Final handling acknowledgement recorded by `record_ack`:
- `version`, `run_id`, `task_id`, `origin_thread_id`, `message_id`, `payload_digest` (must match earlier records)
- `resolution_decision` (must match `resolution.decision`)
- `resolved_at` (must match `resolution.resolved_at`)
- `acknowledged_at` (`Timestamp`)

**ACK semantics:**
- Early ACK before `resolution.json` is persisted is rejected (`InvalidOrder`).
- **ACK only means handled**: it confirms the origin thread persisted and closed out its resolution (`accepted`, `rejected`, or `failure_explained`). ACK does **not** mean accepted and does **not** mean merely seen.

## 5. Derived States and Pending Projection

State is derived strictly from the actual validated records on disk:

| State | Records Present | Included in `pending`? | Meaning / Next Action |
| :--- | :--- | :--- | :--- |
| `created` | `run` | Yes | Awaiting final delivery |
| `awaiting_review` | `run`, `delivery(success)` | Yes | Origin thread must claim and review |
| `review_claimed` | `run`, `delivery(success)`, `claim` | Yes | Claimed; must persist `accepted` or `rejected` |
| `awaiting_explanation` | `run`, `delivery(failure)` | Yes | Origin thread must claim and explain failure |
| `explanation_claimed` | `run`, `delivery(failure)`, `claim` | Yes | Claimed; must persist `failure_explained` |
| `ack_pending` | `run`, `delivery`, `claim`, `resolution` | Yes | Preserves original decision; verify ACK only (never re-review) |
| `completed` | `run`, `delivery`, `claim`, `resolution`, `ack` | **No** | Handled and acknowledged (including `rejected` and `failure_explained`) |
| `inconsistent` | Corrupt, partial, out-of-order, mismatched, or unsafe entry | Yes | Surfacing errors visibly; manual inspection required |

- `pending` lists entries sorted deterministically by `run_id` / entry name.
- Invalid or corrupt entries are never silently ignored or accepted; healthy entries remain visible alongside errors.
- `ack_pending` explicitly preserves the persisted `resolution` decision and instructs the operator to verify/record ACK without re-reviewing.

## 6. Read-Only CLI Reference

Supported commands (all strictly read-only; never create or modify directories or records):

- `pairtern --help` (or `ptern --help`): display usage and exit codes.
- `pairtern [--store-root <DIR>] status <RUN_ID>` (or `ptern [--store-root <DIR>] status <RUN_ID>`): inspect a single run's derived state, IDs, resolution, ACK state, and actionable next step.
- `pairtern [--store-root <DIR>] pending` (or `ptern [--store-root <DIR>] pending`): list all incomplete and inconsistent runs sorted deterministically.

- `pairtern pending --summary` emits a single JSON object with `total`, `by_state` and `has_inconsistent`. Counts include only states present in the pending list. Completed runs and identifiers are omitted. Inconsistent entries remain counted with exit code 1. The query errors match `--json`. Choose one format.
- `pairtern pending --json` produces one JSON object on stdout. Empty stores return `{"entries":[],"has_inconsistent":false}`. The default text format is unchanged.

Each entry contains only `run_id`, `state`, `verify_ack_only` and `issue_count`. A true `verify_ack_only` means the decision already exists. Check the ACK without reviewing again. An inconsistent entry sets `has_inconsistent` to true and returns exit code 1 while preserving the other entries. If the directory or store cannot be read, the command returns exit code 1 and a single `error` field containing `cwd_unavailable` or `pending_unavailable`. Treat entry names as untrusted data. A listing never grants permission to claim a run.

In the Rust library API, `PendingReport::total_issue_count(&self) -> usize` sums the issue counts across all pending entries, counting repeated issue messages separately regardless of entry state or flags. This helper is distinct from the unchanged per-entry `issue_count` field in `pairtern pending --json` and does not alter `pairtern pending --summary` or any CLI output.

Also in the Rust library API, `PendingReport::entries_with_issues(&self) -> usize` counts how many pending entries have a nonempty `issues` list, counting each affected entry at most once regardless of duplicate messages, entry state, flags, or repeated `run_key` values. Unlike `total_issue_count`, which sums all issue messages across entries, `entries_with_issues` reports the affected entry count, and `pairtern pending --summary` and all other CLI outputs remain unchanged.

No `claim`, `finish`, or write subcommands exist in W02.

### Missing Store and Error Behavior
- Missing `.pairtern` root: `pairtern pending` succeeds with empty output (`No pending runs.`) and exit code `0`, without creating any directory; `pairtern status <RUN_ID>` prints an error and exits with code `1`.
- Invalid CLI arguments, unknown commands, or invalid `<RUN_ID>`: prints a clear English error and exits with code `2` (never panics).
- Corrupt/inconsistent run or store error: surfaces the issue visibly and exits with code `1`.
- CLI output never prints raw payloads, prompts, or secrets.
