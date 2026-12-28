# PairTern Handoff Core Guide

English · [简体中文](handoff.zh-CN.md) · [PairTern](../README.md)

## Overview

PairTern runs one simulated task and saves its delivery. The bound origin claims the run, checks the evidence against the original criteria and supplies a decision. PairTern verifies the saved decision before recording an acknowledgment (ACK).

This guide documents the **Rust library API only**. Handoff operations are not exposed as CLI subcommands.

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

- **Library core only**: no CLI commands or host runtime integrations are included.
- **Mock host only**: only the deterministic in-process `MockHost` implementation is provided.
- **Offline and self-contained**: performs no external process spawning, shell execution, network I/O, Git operations, or credential handling.
- **No automatic recovery**. Reading notification state never retries delivery. At-most-once host invocation does not guarantee delivery across crashes or protect against malicious filesystem changes.
