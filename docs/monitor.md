# PairTern Monitor (Phase 1: Offline Snapshot & Terminal View)

English · [简体中文](monitor.zh-CN.md) · [PairTern](../README.md)

PairTern Monitor provides a strictly read-only, vendor-neutral task snapshot (`monitor-snapshot`) and refreshing terminal view (`monitor --cli`) for Windows solo developers so progress remains visible during hidden asynchronous handoff dispatches without polling AI APIs or touching formal protocol state.

## Architecture (L0 / L1 / L2)

- **L0 — Formal Facts (Source of Truth)**: existing protocol records under `<store_root>/.pairtern/runs/<run_id>/`, verified delivery artifacts under `.pairtern/artifacts/<run_id>/result.json`, and notification records under `.pairtern/notifications/<run_id>/`. Monitor never adds files to `runs/<run_id>/` and never alters formal records, whitelists, or bindings. Formal state (`inconsistent`, `completed`, `ack_pending`, `review_claimed`, `explanation_claimed`, `awaiting_review`, `awaiting_explanation`) always overrides provisional live sidecar files.
- **L1 — Vendor-Neutral Observation Layer (`src/monitor.rs`, `src/monitor_storage.rs`)**: defines `MonitorMeta`, `MonitorLive`, `ParsedMonitorEvent`, `NormalizedMonitorEvent` (with optional backward-compatible `step_id` and `step_lifecycle`), `MonitorSnapshot`, and `DisplayStatus` with injected actor metadata (`kind`, `label`, optional `model`). Step correlation uses structured `(step_id, step_lifecycle)` only with completion-first deduplication (never reverse-parsing display text). All monitor filesystem I/O (`ensure_run_monitor_dir`, `alive.lock` acquisition/release, `meta.json`, `live.json`) runs strictly on the detached background thread; formal dispatch callers only perform bounded in-memory work, atomics, and `try_send` without waiting on disk, locks, or thread exit. Works uniformly for `Codex × Gemini`, `Claude × Codex CLI`, or unknown actor pairs.
- **L2 — AGY Real-Time Translator (`src/live.rs`)**: strictly pure function `parse_agy_live_event(line: &[u8]) -> Option<ParsedMonitorEvent>` that never reads system clocks or global state, extracts only optional source timestamps (`source_at`) and structured neutral facts, and lets the receive layer stamp ingest capture time before enqueueing (preserving capture time under delayed consumption and preventing timestamp regression). Incremental 8 KiB chunked stdout reading (up to 64 KiB per line; oversized lines emit a capture-timestamped heartbeat only while raw bytes remain intact for formal validation) forwards via non-blocking `try_send`. Never parses shell semantics, never infers test pass/fail, and never treats stream `result` as formal delivery.

## Sidecar Storage (`<store_root>/.pairtern/monitor/<run_id>/`)

Observation starts **only** after formal `create_run` succeeds for real tasks (`handoff worktree`, `handoff develop`, `handoff bundle`). `handoff doctor` creates zero runs or sidecars; simulated runs (`simulate`, `handoff start`) create no sidecars and are labeled `source: "simulation"`.

| File | Schema / Limit | Purpose |
| --- | --- | --- |
| `meta.json` | `pairtern.monitor.meta.v1`, `<= 4096` bytes | Written once with mode, injected orchestrator/executor labels, safe workspace basename (omitted for pure proposals), `allowed_count`, up to 8 safe relative `allowed_preview` paths, `timeout_secs`, and `started_at`. |
| `alive.lock` | Exclusive Windows `share_mode(0)` | Acquired and released strictly on the detached monitor background thread (never on the formal dispatch thread), with cancellation rechecks after every initialization step so late locks/activity are never left behind. Never clears worktree locks. Read-only probing interprets OS error 32 (`ERROR_SHARING_VIOLATION`) as `lock_held` (proves dispatcher lock only, not executor subprocess liveness). An openable leftover lock reports `interrupted` **only** after re-verifying the formal run is still `created` with no delivery. |
| `live.json` | `pairtern.monitor.live.v1`, `< 16384` bytes | Provisional (`untrusted_provisional: true`) stage (`starting`, `executing`, `verifying_worktree`, `recording_delivery`, `notifying`, `finished_success`, `finished_failure`), step counts, active step, up to 15 recent events (`<= 120` UTF-8 bytes each, backward-compatible with legacy v1 records without `step_id`/`step_lifecycle`), `truncated_events`, and `dropped_events`. Throttled `>= 1s` for normal events, immediate best-effort on stage/terminal transitions (non-blocking caller `finish`), published via same-directory unique temp file + atomic `rename` (skips on conflict; never deletes before replace). |
| `last_preflight_error.json` | `pairtern.monitor.preflight_error.v1`, `<= 2048` bytes (optional) | Read-only display when present with a whitelisted diagnostic code within 10 minutes and newer than the latest formal `created_at`. **Phase 1 omits automatic writes on CLI preflight failures** to preserve PairTern's strict zero-write-on-failure guarantee. |

All readers validate every path component with exact case matching, reject symlinks/junctions/reparse points and cross-run mismatches, enforce byte limits, and **never create files or directories**. Corrupt, half-written, oversized, or wrong-version sidecars degrade safely without affecting formal status.

## CLI Usage

Both commands work **without** `CODEX_THREAD_ID`, perform zero writes, and validate both explicit `--store-root <DIR>` and the default current working directory (`cwd`).

```powershell
# Unified vendor-neutral JSON snapshot (default limit 50; exit code aligned with `pending --json`)
pairtern --store-root D:\private-store monitor-snapshot
pairtern monitor-snapshot --limit 25

# Read-only terminal view refreshing every 2 seconds (Ctrl+C to exit; zero background residue)
pairtern --store-root D:\private-store monitor --cli
```

### Exit Codes (`monitor-snapshot`)

- `0`: query succeeded and `has_inconsistent == false`
- `1`: `has_inconsistent == true`, unsafe/invalid resolved store root (e.g., junction/reparse point/non-directory), or I/O error
- `2`: invalid CLI usage, invalid `--limit`, relative path, or UNC `--store-root` (zero writes)

## Display Semantics & Privacy Boundaries

- **Long silence (`>= 90s`)**: a `created` run with `alive.lock` held transitions from `running` (`< 90s`) to `running_silent` (`>= 90s`) without reporting failure. Host verification (`verifying_worktree`) is shown truthfully as host worktree verification (`next_actor: "host"`), never as executor development.
- **Interrupted**: reported only when a stale `alive.lock` is confirmed openable and formal re-check confirms `created` without delivery; advises checking the original session and persisted state without auto-redispatching.
- **ACK pending (`ack_pending`)**: sets `verify_ack_only: true` and instructs verifying ACK only (do not re-review).
- **Completed (`completed_accepted` / `completed_rejected` / `completed_failure_explained`)**: includes `resolved_at` and `acknowledged_at`, never echoes raw review reason/evidence prose, and explicitly notes that handled/accepted does not imply merged or committed.
- **Notifications**: displayed independently (`accepted`, `rejected`, `uncertain`, `missing_unknown`, `conflict` with `binding_valid` and `detail_code`) without altering formal run state.
- **Zero-leak output & display `run_id` sanitization**: display `run_id` values validate run-ID syntax, control/bidi characters, and secret patterns (including syntax-valid sensitive IDs such as `sk-...`, `ghp_...`, or `bearer...`), emitting safe sequential placeholders (`[invalid-run-id-N]` / `[redacted-run-id-N]`) while preserving `issue_count`, `has_inconsistent`, exit codes, and internal binding/path lookups. Never exposes raw prompts, proposals, model answers, reasoning, command arguments, credentials/tokens, `CODEX_THREAD_ID`/session UUIDs, absolute worktree paths, raw error strings, or terminal control characters.
- **Bilingual Chinese fallback terminal view (`monitor --cli`)**: displays primary Chinese status, dynamic next actor, 4-stage flow (`建档→执行→原会话复核→结束`), explicit Chinese guidance for `>= 90s` silence (not failure), interruption (do not auto-redispatch), ACK pending (do not re-review), notification (not acceptance), and separation of review decision from merge/integration, while keeping 2s refresh, up to 8 recent events, and up to 5 recent history runs.

## Phase 1 Non-Goals

Phase 1 intentionally excludes Web UI, GUI (egui/Tk), automatic popups, store-root registry, shell command classification, state-mutating endpoints, auto-approval, and lock-clearing commands.
