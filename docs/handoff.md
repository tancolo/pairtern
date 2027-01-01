# PairTern Handoff Core Guide

English · [简体中文](handoff.zh-CN.md) · [PairTern](../README.md)

## Overview

For a real task, see [Live development](live.md). On Windows, `handoff doctor` checks prerequisites and `handoff develop` sends a single text request to Gemini. The simulated `start` command remains separate. Both paths use the same persisted review protocol. The bound origin claims the run, checks the evidence against the original criteria and supplies a decision. PairTern verifies the saved decision before recording an acknowledgment (ACK).

This guide documents both the **Rust library API** and the **`ptern handoff` CLI interface** (available through the existing `pairtern.exe` and `ptern.cmd` launcher). For `start`, real host notification sending remains **disabled by policy** on Windows (preflight blocks with zero writes) and is rejected on non-Windows platforms without falling back to `MockHost`.

## CLI Interface (`ptern handoff`)

All handoff CLI operations resolve `.pairtern/` under the current working directory (`cwd`) by default, or under an optional explicit stable private root supplied via `--store-root <DIR>` (accepted before or after the subcommand; relative paths, UNC paths, traversal, symlinks, junctions, and reparse points are rejected with exit code `2` and zero writes). Caller identity is read strictly from `CODEX_THREAD_ID` via `pairtern::trusted::OriginBinding::resolve` (with no CLI override flag and no default identity). Offline `handoff pack` and `handoff doctor --print-profile` do not require `CODEX_THREAD_ID`. Plain `handoff doctor` reports local checks without a thread, but full preflight still fails. Every handoff subcommand emits a **single JSON object** to stdout.

### Subcommands

- `ptern handoff doctor [--print-profile]`: checks pinned executables, context isolation, and confirmed AGY CLI version without querying login, account, usage, quota, or available models. With `--print-profile`, outputs candidate paths and SHA-512/SHA-256 hashes (plus version only when matching an existing pin) without auto-trusting, saving `live.json`, or executing unknown programs.
- `ptern handoff worktree`: runs one bounded Gemini turn in a clean exclusive real linked Git worktree verified via fixed read-only Git (`--no-optional-locks`, `core.fsmonitor=false`) and independent bounded snapshots. Reads strict JSON `{worktree, prompt, allowed, timeout_secs}` on stdin plus two independently optional explicit observation-only strings: `task_code` (ASCII alphanumeric start, followed by ASCII alphanumeric / `.` / `_` / `-`, max 80 bytes) and `task_title` (single-line UTF-8 including Chinese, max 120 characters and 360 UTF-8 bytes). The caller/generator must pass `task_code` and `task_title` explicitly when desired; PairTern never infers them from `prompt`, paths, or `run_id`, rejects null/empty/oversized/control/bidi/secret/UUID/path-like values before launch (`exit 2`, zero writes), and leaves historical tasks unchanged. Both fields are stored strictly in `.pairtern/monitor/<run_id>/meta.json` and exposed in `monitor-snapshot` / Web `/api/snapshot` as observation labels only (never affecting worktree authorization, task binding, worker prompt, formal protocol records, notifications, or review). Delivers a `pairtern.worktree.summary.v2` summary with bounded redacted native facts (`independent_proof: false`, `claims_final_verification: false`), or a safe failure code plus bounded `failure_details` behind `claim`/`evidence` while notifications remain fixed identifiers only.
- `ptern handoff start <correct|flawed|failure>`: delegates strictly to Windows `pairtern::native::start` (rejected on non-Windows; never falls back to `MockHost`). Real host sending is currently disabled by policy, so preflight rejects with exit code `1` and zero writes. If a delivery is created and host notification is not accepted (for example `LaunchBlocked`), the command preserves `run_id`, delivery records, and notification receipt state and exits `1`.
- `ptern handoff inspect <RUN_ID>`: read-only verification via `inspect_handoff_notification` without resending.
- `ptern handoff claim <RUN_ID>`: exclusive claim via `claim_handoff`; only the first successful claim emits `claim_receipt`.
- `ptern handoff evidence <RUN_ID>`: reads a `ClaimReceipt` JSON object from stdin (max 64 KiB, strict schema, no duplicate/unknown keys or trailing data; `claim_receipt.run_id` must match `<RUN_ID>`) and returns original task criteria plus explicitly untrusted delivery evidence without precomputed verdicts or scenario labels.
- `ptern handoff finish <RUN_ID>`: reads `{claim_receipt, decision, reason, evidence}` JSON from stdin (max 64 KiB, strict schema, non-blank `reason` and `evidence`, matching `run_id`) and submits it via `finish_handoff`. Failed deliveries allow only `failure_explained`. Rejected candidates also archive cleanly with exit code `0`. If a run is already resolved without ACK (`ack_pending`), the CLI reports `ack_pending_verify_only` (`verify_ack_only: true`) and refuses re-review.

### Output Fields, Diagnostics, and Exit Codes

Every `ptern handoff` response is a single JSON object that separates four independent status fields without inferring unknown values:

- `delivery_outcome`: `success`, `failure`, or `unknown`
- `notification_status`: `accepted`, `rejected`, `uncertain`, or `unknown` (kept `unknown` when a receipt is missing or not part of the operation report, such as `finish`)
- `review_status`: `not_started`, `awaiting_review`, `awaiting_explanation`, `review_claimed`, `explanation_claimed`, `accepted`, `rejected`, `failure_explained`, `resolved`, `inconsistent`, or `unknown`
- `ack_status`: `not_recorded`, `pending_verify_only`, `recorded`, `inconsistent`, or `unknown`

Failures report fixed short `diagnostic_code` values and never echo raw user input, environment values, executable paths, full local paths, or underlying error text.

- Exit `0`: operation succeeded (including archiving a `rejected` candidate or `failure_explained` run).
- Exit `1`: origin, run-state, protocol, or host failure (including preflight policy denial and post-delivery non-accepted notifications).
- Exit `2`: invalid CLI usage, invalid arguments/run ID, or malformed/mismatched stdin (zero writes).

### Tool-Drift Boundary Behavior

For `start`, real host sending remains closed and PairTern does not implement a tool updater. Two host-launch boundaries are enforced and covered by offline tests using injected transport doubles (`pairtern::trusted::start_with_transport`):

1. **Pre-start policy denial (`Preflight`)**: exits `1` with `diagnostic_code = "start_preflight_blocked"`, performs zero run writes under `.pairtern/`, and never echoes executable paths or raw diagnostics.
2. **Post-delivery `LaunchBlocked`**: exits `1` with `diagnostic_code = "notification_rejected"` and `notification_reason_code = "launch_blocked"`, preserving `run_id`, delivery records, and the rejected `receipt.json`. Repeating `ptern handoff inspect <RUN_ID>` invokes no additional transport calls, keeps `receipt.json` bytes unchanged, emits no automatic retry instructions, and never echoes executable paths or raw diagnostics.

Live dispatch is currently blocked by the compatibility check. Live examples below are for reference only. Run `ptern setup` interactively to select or update installations. See [setup and diagnostics](live.md).

### CLI Workflow Example (`ptern handoff`)

```powershell
# Run from the original trusted Codex session. Never set or override CODEX_THREAD_ID.

# Real host sending is currently disabled by policy: this exits 1 with zero writes.
ptern handoff start correct

# Dispatch a bounded worktree run with explicit observation-only task_code and task_title
# (both fields are independently optional; callers must pass them explicitly, and historical runs are untouched):
@{
  worktree = $LinkedWorktree
  prompt = "Implement the bounded change and run offline verification."
  allowed = @("src/monitor.rs", "tests/monitor.rs")
  timeout_secs = 900
  task_code = "TASK-042-PTERN-M38C-METADATA-V1"
  task_title = "补齐业务任务编号与标题元数据"
} | ConvertTo-Json -Depth 4 -Compress | ptern --store-root $PrivateStore handoff worktree

# For an existing handoff run under cwd/.pairtern/:
ptern handoff inspect <RUN_ID>

# Claim once and pass the emitted claim_receipt verbatim via stdin:
$claim = ptern handoff claim <RUN_ID> | ConvertFrom-Json
$claim.claim_receipt | ConvertTo-Json -Compress | ptern handoff evidence <RUN_ID>

# Submit an independent external review decision via stdin:
@{
  claim_receipt = $claim.claim_receipt
  decision = "accepted"
  reason = "All five leap-year checks matched the original criteria."
  evidence = "Verified 2023, 2024, 1900, 2000, and 2100 against Gregorian rules."
} | ConvertTo-Json -Depth 5 -Compress | ptern handoff finish <RUN_ID>
```

## Public Library API

All handoff types and entry points are exported from the `pairtern` crate root and organized across three modules:

- **`pairtern::host`**:
  - `SessionUuid`: canonical lowercase non-nil UUID derived from explicit host session identity.
  - `HostContext`: explicit trusted host identity (`SessionUuid` + `ThreadId`) passed into every handoff call. Rejects missing, malformed, nil, or simulated-origin identities.
  - `EventId`: deterministic, versioned event identifier (`evt-v1-<sha256-hex>`) bound to immutable run and delivery fields.
  - `SafeReasonCode`: bounded lowercase ASCII reason code for notification receipts.
  - `NotificationEvent`: safe, immutable notification payload containing only validated identifiers and constant instructions.
  - `HostDispatchResult`: host queue outcome (`Accepted`, `Rejected`, `Timeout`, `Unknown`).
  - `NotificationHost` and `MockHost`: injectable host trait and deterministic in-process mock host for tests and offline embedding.
- **`pairtern::notification`**:
  - `NotificationIntentRecord` (`intent.json`) and `NotificationReceiptRecord` (`receipt.json`).
  - `NotificationReceiptStatus` (`Accepted`, `Rejected`, `Uncertain`), `UncertainReason` (`Timeout`, `Unknown`), and `NotificationReceiptState` (`Recorded`, `MissingUnknown`).
  - `compute_event_id`, `build_safe_notification_message`, `notification_dir`, `intent_path`, `receipt_path`.
- **`pairtern::handoff`**:
  - `start_handoff` / `start_handoff_with_deps`: exclusively reserves a fresh run, executes the simulated task once, persists `result.json` and `delivery.json`, verifies both from disk, persists `intent.json` before notifying the bound origin once, and persists `receipt.json`.
  - `dispatch_handoff_notification` / `dispatch_handoff_notification_with_deps` only verify existing state and return `dispatched_now = false`. A missing intent is an error. Only the start functions create the intent and call the host.
  - `inspect_handoff_notification` / `inspect_handoff_notification_with_deps`: read-only inspection of persisted notification records without resending.
  - `claim_handoff` / `claim_handoff_with_deps`: exclusively claims a delivered handoff run for the bound origin and issues a deterministic `ClaimReceipt`.
  - `load_review_evidence` / `load_review_evidence_with_deps`: re-verifies all on-disk records and `ClaimReceipt`, returning `ReviewEvidenceBundle` with original task criteria and untrusted delivery data (never a precomputed verdict).
  - `finish_handoff` / `finish_handoff_with_deps`: accepts `ExternalReviewSubmission` (`ClaimReceipt`, `ResolutionDecision`, non-empty `reason` and `evidence`), persists `resolution.json`, re-verifies every persisted record and artifact byte digest from disk, and then records `ack.json`.

## Usage Flow and Example

Each stage takes an explicit `HostContext` and re-reads persisted files from disk, so separate process invocations can run each stage without shared in-memory state:

```rust
use std::path::Path;
use pairtern::{
    ExternalReviewSubmission, HandoffStartOptions, HostContext, MockHost, NonEmptyText,
    ResolutionDecision, SimulationScenario, claim_handoff, finish_handoff,
    load_review_evidence, start_handoff,
};

fn run_offline_handoff(store_root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let host_ctx = HostContext::new(
        "11111111-2222-4333-8444-555555555555",
        "origin-thread-alpha",
    )?;
    let host = MockHost::accepting();

    // 1. Reserve run, execute simulated task once, persist delivery, and notify bound origin.
    let started = start_handoff(
        store_root,
        &host_ctx,
        HandoffStartOptions::new(SimulationScenario::Correct),
        &host,
    )?;

    // 2. Bound origin exclusively claims the delivery.
    let grant = claim_handoff(store_root, &host_ctx, &started.run_id)?;

    // 3. Bound origin loads verified delivery payload as untrusted data.
    let bundle = load_review_evidence(store_root, &host_ctx, &grant.claim_receipt)?;
    let candidate = bundle.untrusted_evidence.success_candidate().ok_or("expected success")?;
    let expected = [(2023, false), (2024, true), (1900, false), (2000, true), (2100, false)];
    let matches = candidate.computed_results.len() == expected.len()
        && expected.iter().all(|&(year, leap)| {
            candidate.tested_years.contains(&year)
                && candidate.computed_results.iter().any(|r| r.year == year && r.is_leap == leap)
        });
    let (decision, reason) = if matches {
        (ResolutionDecision::Accepted, "All five results and coverage checks passed.")
    } else {
        (ResolutionDecision::Rejected, "A required answer or coverage check failed.")
    };

    // 4. External reviewer supplies its own decision, reason, and evidence.
    let finished = finish_handoff(
        store_root,
        &host_ctx,
        ExternalReviewSubmission {
            claim_receipt: grant.claim_receipt,
            decision,
            reason: NonEmptyText::new(reason)?,
            evidence: NonEmptyText::new("Compared answers and reported coverage for 2023, 2024, 1900, 2000 and 2100.")?,
        },
    )?;

    assert_eq!(finished.resolution.decision, decision);
    Ok(())
}
```

## On-Disk Files and State Layout

All state lives under `<base_path>/.pairtern/`:

- **Protocol records** (`.pairtern/runs/<run_id>/`): contains only canonical protocol files (`run.json`, `delivery.json`, `claim.json`, `resolution.json`, `ack.json`). No notification or extra files are placed in `runs/<run_id>/`.
- **Delivery artifact** (`.pairtern/artifacts/<run_id>/result.json`): immutable delivery payload bound by SHA-256 digest to `delivery.json`.
- **Notification records** (`.pairtern/notifications/<run_id>/`):
  - `intent.json`: persisted exclusively **before** invoking `NotificationHost::notify_origin`. Enforces at-most-once notification even under concurrent or late attempts or when `receipt.json` is absent.
  - `receipt.json`: persisted separately **after** `NotificationHost::notify_origin` returns, capturing `accepted`, `rejected`, or `uncertain` (`timeout` or `unknown`) plus safe reason code and elapsed timing.
  - `receipt_conflict.json` records the observed host outcome and the digest of a conflicting receipt. Start fails and preserves the existing receipt. With a verified conflict, inspection and claiming fail. Public dispatch reports `MissingUnknown` without resending.

Notification outcomes are separate from delivery outcomes: if the host rejects or times out on a notification, `delivery.json` and `result.json` remain intact and the run stays pending (`awaiting_review` or `awaiting_explanation`). An `accepted` notification receipt is **not** a claim or an ACK. If the bound origin wakes immediately before `receipt.json` is written, the origin can claim and finish if the intent and all other required records validate, while the missing receipt is reported as `MissingUnknown` and never triggers a resend.

## Security Model and Invariants

- **Claim validation** checks the run directory before writing and again before granting access. Unexpected entries present at the first check prevent claim creation. A later change can leave a claim on disk without a grant.
- **Local trusted caller boundary**: `HostContext` is injected explicitly on every call. PairTern performs no OS user authentication, no environment or session probing, and maintains no globally mutable context.
- **Simulated origin isolation**: the default simulated origin constant used by standalone simulations is forbidden in handoff contexts, and ordinary simulation runs without handoff `intent.json` cannot be claimed through handoff APIs.
- **Safe notification messages**: `NotificationEvent.message` is generated from a fixed constant template containing only validated identifiers (`event_id`, `run_id`, `task_id`, `message_id`) and an explicit statement that notifications are informational only and grant no new authorization. Artifact payloads, scenario labels, expected decisions, local filesystem paths, and host stdout are never interpolated.
- **Claim-bound integrity receipt**: `ClaimReceipt` is separate from `NotificationReceiptRecord`. Its `binding_digest` is a deterministic SHA-256 binding over immutable persisted records including `claim.json` (it is an integrity binding, not a secret) and is recomputed and checked from disk on every evidence read and finish call.
- **Independent external decisions**: `load_review_evidence` returns original task criteria and untrusted payload data without precomputed verdicts or scenario labels. Failed deliveries never expose a success candidate and allow only `FailureExplained`; successful deliveries allow only `Accepted` or `Rejected`.
- **Fail-closed resolution and ACK verification**: `finish_handoff` freezes the expected `ResolutionRecord` before writing, verifies both the returned record and freshly persisted `resolution.json` (including `decision`, `reason`, `evidence`, and `resolved_at`), re-verifies delivery, claim, intent, `ClaimReceipt`, and `result.json` bytes, and invokes no injectable callbacks between final verification and `record_ack`. Failed resolution never writes ACK; failed ACK preserves `resolution.json` in `ack_pending` (`verify_ack_only`) without allowing re-review or re-finishing.
- **Windows local path and schema hardening**: validates `base_path` and its ancestors against symlinks, junctions, and reparse points; enforces exact-case directory lookups; bounds record file sizes; rejects non-object JSON, unknown fields, and duplicate JSON keys at any depth; commits files via exclusive `create_new` temporary files synced and hard-linked without overwriting; and cleans only its own created temporary files.

## Designing a Future Host Adapter

Future host adapters can integrate cleanly with this library without modifying core protocol logic:

1. Obtain the host's session UUID and origin thread identifier from the host runtime and construct an explicit `HostContext` per operation.
2. Implement the `NotificationHost` trait so `notify_origin` delivers `NotificationEvent` only to the bound origin and maps queue outcomes strictly to `HostDispatchResult` (`Accepted`, `Rejected`, `Timeout`, or `Unknown`) using bounded `SafeReasonCode` values rather than raw stdout or diagnostic text.
3. Call `start_handoff` to execute and deliver the task, and when the bound origin handles the run (even in a fresh process), call `claim_handoff`, `load_review_evidence`, perform independent review, and call `finish_handoff`.

## Scope and Limitations

- **Simulation and library core**: `ptern handoff` exposes `start`, `inspect`, `claim`, `evidence`, and `finish` on top of the library core. `start` calls the Windows native entry point whose real host sending remains disabled by policy (preflight rejects with exit `1` and zero writes; non-Windows is rejected without falling back to `MockHost`). Offline tests inject transport doubles via `pairtern::trusted::start_with_transport`.
- **No extra control paths or tool updater**: no resend, retry, recovery, unlock, auto-decision, or built-in tool updater commands are provided.
- **Offline simulation**: performs no network I/O, Git operations, or credential handling.
- **No automatic recovery**. Reading notification state (`inspect`) never retries delivery or alters `receipt.json`. At-most-once host invocation does not guarantee delivery across crashes or protect against malicious filesystem changes.
