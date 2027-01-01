# PairTern Monitor (Offline Snapshot, Terminal View & Built-in Local Web Dashboard)

English · [简体中文](monitor.zh-CN.md) · [PairTern](../README.md)

PairTern Monitor provides a strictly read-only, vendor-neutral observation stack for Windows solo developers — covering JSON snapshots (`monitor-snapshot`), a refreshing terminal view (`monitor --cli`), and a built-in IPv4 loopback Local Web dashboard (`monitor` / `monitor --no-open`) — so hidden asynchronous handoff dispatches stay observable without polling AI APIs, opening external connections, or touching formal protocol records.

## Architecture (L0 / L1 / L2)

- **L0 — Formal Facts (Source of Truth)**: existing protocol records under `<store_root>/.pairtern/runs/<run_id>/`, verified delivery artifacts under `.pairtern/artifacts/<run_id>/result.json`, and notification records under `.pairtern/notifications/<run_id>/`. Monitor never adds files to `runs/<run_id>/` and never alters formal records, whitelists, or bindings. Formal state (`inconsistent`, `completed`, `ack_pending`, `review_claimed`, `explanation_claimed`, `awaiting_review`, `awaiting_explanation`) always overrides provisional live sidecar files.
- **L1 — Vendor-Neutral Observation Layer (`src/monitor.rs`, `src/monitor_storage.rs`)**: defines `MonitorMeta`, `MonitorLive`, `ParsedMonitorEvent`, `NormalizedMonitorEvent` (with optional backward-compatible `step_id` and `step_lifecycle`), `MonitorSnapshot`, and `DisplayStatus` with injected actor metadata (`kind`, `label`, optional `model`). Step correlation uses structured `(step_id, step_lifecycle)` only with completion-first deduplication (never reverse-parsing display text). All monitor filesystem I/O (`ensure_run_monitor_dir`, `alive.lock` acquisition/release, `meta.json`, `live.json`) runs strictly on the detached background thread; formal dispatch callers only perform bounded in-memory work, atomics, and `try_send` without waiting on disk, locks, or thread exit. Works uniformly for `Codex × Gemini`, `Claude × Codex CLI`, or unknown actor pairs.
- **L2 — AGY Real-Time Translator (`src/live.rs`)**: strictly pure function `parse_agy_live_event(line: &[u8]) -> Option<ParsedMonitorEvent>` that never reads system clocks or global state, extracts only optional source timestamps (`source_at`) and structured neutral facts, and lets the receive layer stamp ingest capture time before enqueueing. Incremental 8 KiB chunked stdout reading (up to 64 KiB per line; oversized lines emit a capture-timestamped heartbeat only while raw bytes remain intact for formal validation) forwards via non-blocking `try_send`. Never parses shell semantics, never infers test pass/fail, and never treats stream `result` as formal delivery.
- **Local Web & Launcher Layer (`src/monitor_web.rs`, `src/monitor_launch.rs`, `src/monitor_stores.rs`, `assets/monitor.html`)**: embeds a single offline Chinese HTML/CSS/JS page via `include_str!` and serves strictly `GET /` and `GET /api/snapshot` on `127.0.0.1:0` using only `std::net::TcpListener`. Consumes L1 JSON directly without reconstructing protocol state or parsing vendor streams in the browser.

## Sidecar Storage (`<store_root>/.pairtern/monitor/<run_id>/`)

Observation starts **only** after formal `create_run` succeeds for real tasks (`handoff worktree`, `handoff develop`, `handoff bundle`). `handoff doctor` creates zero runs or sidecars; simulated runs (`simulate`, `handoff start`) create no sidecars and are labeled `source: "simulation"`.

| File | Schema / Limit | Purpose |
| --- | --- | --- |
| `meta.json` | `pairtern.monitor.meta.v1`, `<= 4096` bytes | Written once with mode, injected orchestrator/executor labels, safe workspace basename (omitted for pure proposals), `allowed_count`, up to 8 safe relative `allowed_preview` paths, `timeout_secs`, and `started_at`. |
| `alive.lock` | Exclusive Windows `share_mode(0)` | Acquired and released strictly on the detached monitor background thread (never on the formal dispatch thread), with cancellation rechecks after every initialization step. Never clears worktree locks. Read-only probing interprets OS error 32 (`ERROR_SHARING_VIOLATION`) as `lock_held` (proves dispatcher lock only, not executor subprocess liveness). An openable leftover lock reports `interrupted` **only** after re-verifying the formal run is still `created` with no delivery. |
| `live.json` | `pairtern.monitor.live.v1`, `< 16384` bytes | Provisional (`untrusted_provisional: true`) stage (`starting`, `executing`, `verifying_worktree`, `recording_delivery`, `notifying`, `finished_success`, `finished_failure`), step counts, active step, up to 15 recent events (`<= 120` UTF-8 bytes each), `truncated_events`, and `dropped_events`. Throttled `>= 1s` for normal events, immediate best-effort on stage/terminal transitions, published via same-directory unique temp file + atomic `rename`. |
| `last_preflight_error.json` | `pairtern.monitor.preflight_error.v1`, `<= 2048` bytes (optional) | Read-only display when present with a whitelisted diagnostic code within 10 minutes and newer than the latest formal `created_at`. Automatic writes on CLI preflight failures remain disabled to preserve zero-write-on-failure guarantees. |

All readers validate every path component with exact case matching, reject symlinks/junctions/reparse points and cross-run mismatches, enforce byte limits, and **never create files or directories**. Corrupt, half-written, oversized, or wrong-version sidecars degrade safely without affecting formal status.

## CLI Usage

All monitor commands work **without** `CODEX_THREAD_ID`, perform zero writes, and validate both explicit `--store-root <DIR>` and the default current working directory (`cwd`).

```powershell
# Local Web dashboard (binds 127.0.0.1:<ephemeral>, opens trusted Edge --app window with fallback)
pairtern --store-root D:\private-store monitor
pairtern monitor

# Local Web dashboard without launching a browser (prints http://127.0.0.1:<port>/ to stdout)
pairtern --store-root D:\private-store monitor --no-open
pairtern monitor --no-open

# Unified vendor-neutral JSON snapshot (default limit 50; exit code aligned with `pending --json`)
pairtern --store-root D:\private-store monitor-snapshot
pairtern monitor-snapshot --limit 25

# Read-only terminal view refreshing every 2 seconds (Ctrl+C to exit; zero background residue)
pairtern --store-root D:\private-store monitor --cli
```

### Exit Codes

- `0`: query or Local Web session succeeded cleanly (`monitor-snapshot` with `has_inconsistent == false`)
- `1`: `has_inconsistent == true` (`monitor-snapshot`), unsafe/invalid resolved store root (e.g., junction/reparse point/non-directory), bind failure, or I/O error
- `2`: invalid CLI usage (e.g., `--web`, `--cli --extra`, `--no-open --extra`), invalid `--limit`, relative path, or UNC `--store-root` (zero writes)

## Built-in Local Web Security & Lifecycle

- **Loopback & Route Restrictions**: binds strictly `127.0.0.1:0` (IPv4 loopback only) and serves only `GET /` and `GET /api/snapshot` (supporting optional `?store=<opaque_token>` and lightweight `?keepalive=1`). Non-`GET` methods return `405 Method Not Allowed` (`Allow: GET`); request bodies (`Content-Length`, `Transfer-Encoding`, trailing bytes) and duplicate/conflicting critical headers return `400 Bad Request`; missing/invalid `Host` returns `400` and any `Host != 127.0.0.1:<port>` returns `403 Forbidden`; foreign `Origin` or cross-site `Sec-Fetch-Site` returns `403 Forbidden`. All other paths return `404` or `400` without echoing request targets or secrets.
- **Strict Headers & Zero External Resources**: emits no CORS headers (`Access-Control-*` never sent), always sends `Cache-Control: no-store`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and a strict CSP (`default-src 'none'; connect-src 'self'; script-src 'sha256-...'; style-src 'sha256-...'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'; object-src 'none'`). `assets/monitor.html` is 100% offline with zero third-party URLs, fonts, CDNs, inline style attributes, or `innerHTML` concatenation (DOM is built strictly with `createElement` and `textContent`).
- **Resource & Connection Limits**: request headers capped at 4096 bytes (`431`), absolute per-request deadline of 3 seconds (`408`), and concurrency capped at 8 active connections (9th rejected with `503`). Invalid/rejected requests never extend server lifetime.
- **Per-Root Short-Cycle Cache**: `/api/snapshot` shares a short-cycle in-memory snapshot cache isolated per canonical store root so concurrent tabs/clients coalesce onto a single disk scan without leaking across roots.
- **Idle Auto-Shutdown & Visibility Handling**: waits up to 30 seconds for the first valid client connection and auto-exits 60 seconds after the last valid client activity (releasing the port immediately). While the browser tab is visible, the UI refreshes every 2.5 seconds; while hidden, it pauses full snapshots and sends low-frequency lightweight `GET /api/snapshot?keepalive=1` pings. If OS/browser tab freezing causes the server to exit before resume, the page immediately marks the old frame as stale/disconnected and instructs reopening via the launcher rather than displaying stale data as live. Closing the dashboard window never affects background handoff dispatches.

## Windows Double-Click Launcher & Known-Store Discovery

- **Trusted Edge `--app` Launch & Fallback**: explicit user `pairtern monitor` searches trusted Edge locations in strict order — `ProgramFiles(x86)`, `ProgramFiles`, `LOCALAPPDATA` (`Microsoft\Edge\Application\msedge.exe`), verifying every path component is non-reparse — and launches directly with `--app=<loopback_url>`. If Edge is missing, untrusted, or fails to spawn, it falls back to the trusted Windows system default browser launcher (`%SYSTEMROOT%\System32\rundll32.exe` with `url.dll,FileProtocolHandler` and the self-generated loopback URL). If both fail, it prints the local URL and `pairtern monitor --cli` fallback command. Background dispatches never auto-open windows.
- **Double-Click Template (`Open-Monitor.example.cmd`)**: copy `Open-Monitor.example.cmd` to a private location as `Open-Monitor.cmd` and replace `PAIRTERN_EXE` and `PAIRTERN_STORE_ROOT` with your absolute local paths (quoted for spaces). The template launches `pairtern.exe` asynchronously with `start "" /min` and exits immediately without leaving a blocking console window. Keep personal paths out of the repository.
- **Explicit-Root Priority & Asynchronous `known_stores.json` Registration**:
  - Explicit `--store-root <DIR>` always takes priority and binds the server strictly to that root; cross-root selection tokens are rejected with `403`.
  - Without `--store-root`, `pairtern monitor` validates `cwd`. If `<cwd>\.pairtern` exists, it opens `cwd`; otherwise it shows a read-only picker for verified known stores or an empty state without auto-mixing roots. Clients only send session-scoped opaque tokens (`st_<16 hex>`), never raw filesystem paths.
  - Only real explicit `--store-root` dispatches (`handoff develop`, `handoff bundle`, `handoff worktree`) signal a detached background thread to best-effort update `%USERPROFILE%\.pairtern-live\known_stores.json` immediately after `backend.create_run` succeeds and before the worker executes (so even an already-open empty dashboard discovers the new root while the first task is still running). The formal dispatch path never waits on locks, disk, or thread exit, and registration failures never affect delivery or notifications. `known_stores.json` is capped at 10 case-insensitively deduplicated entries (`<= 16 KiB`), updated with bounded locking and atomic same-directory rename. Omitted `--store-root`, preflight/create-run failures, `simulate`, `handoff start`, `handoff doctor`, and all monitor/query commands perform zero registration.

## Display Semantics & Privacy Boundaries

- **Long silence (`>= 90s`)**: a `created` run with `alive.lock` held transitions from `running` (`< 90s`) to `running_silent` (`>= 90s`) without reporting failure or displaying fake progress percentages. Host verification (`verifying_worktree`) is shown truthfully as host worktree verification (`next_actor: "host"`).
- **Interrupted**: reported only when a stale `alive.lock` is confirmed openable and formal re-check confirms `created` without delivery; advises checking the original session first without auto-redispatching.
- **ACK pending (`ack_pending`)**: sets `verify_ack_only: true` and instructs verifying ACK only (do not re-review).
- **Completed (`completed_accepted` / `completed_rejected` / `completed_failure_explained`)**: shows decision category and `resolved_at`/`acknowledged_at`, never echoes raw review reason/evidence prose, and notes that handled/accepted does not imply merged or committed.
- **Notifications**: displayed independently (`accepted`, `rejected`, `uncertain`, `missing_unknown`, `conflict` with `binding_valid` and `detail_code`) as non-acceptance receipts.
- **Zero-leak output**: display `run_id` values sanitize control/bidi characters and secret patterns (`[invalid-run-id-N]` / `[redacted-run-id-N]`), and snapshots never expose raw prompts, proposals, model answers, reasoning, full command arguments, credentials/tokens, `CODEX_THREAD_ID`/session UUIDs, absolute worktree paths, or raw error strings.

## Non-Goals

PairTern Monitor strictly excludes desktop GUI frameworks (egui/Tk), automatic background popups, shell command semantic classification, state-mutating web endpoints, auto-approval, lock-clearing commands, drive scanning, and vendor account config inspection.
