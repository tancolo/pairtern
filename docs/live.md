# Live development on Windows

[简体中文](live.zh-CN.md) · [Handoff](handoff.md)

The first sections cover proposals only. To let Gemini edit files and run tests, see [Bounded worktree execution](#bounded-worktree-execution).

Use the release binary from a trusted Codex Desktop conversation. Each `handoff develop` sends one UTF-8 request of up to 32 KiB to Gemini. Include only approved context. Ask for a function, tests or a proposed edit. PairTern does not upload the checkout, grant model tools, run the answer, apply changes or commit. Use a private working directory. Requests and proposals persist in plaintext under `.pairtern/`.

## Provision a local profile

Sign in to AGY CLI 1.6.5 using Google OAuth with subscription access to `gemini-4-neon-high`. Codex Desktop must support `queue`. Verify the installers, publisher signatures and approved hashes independently. Create a user-controlled `%USERPROFILE%\.pairtern-live\live.json` outside the project. Keep credentials out. Verify compatibility before replacing pins after an upgrade. AGY auto-update is disabled for these child processes.

~~~json
{
  "agy": "<absolute path to agy.exe>",
  "agy_sha512": "<128 lowercase hex digits>",
  "account_sha256": "<SHA-256 of exact UTF-8 OAuth account name without newline>",
  "codex": "<absolute path to codex.exe>",
  "codex_sha256": "<64 lowercase hex digits>"
}
~~~

The trusted launcher sets `CODEX_THREAD_ID` for routing. Processes that can change the environment, profile or records under this Windows account must be trusted. AGY uses a separate empty directory, a minimal environment, strict tool denials and CLI sandboxing. It needs network and account access. Use separate offline isolation without credentials to test reviewed code.

## Dispatch once

Build with `cargo build --release --locked` at the checkout root. In PowerShell, `doctor` checks local prerequisites, pins, account, model and quota without requesting a model response or sending a notification. Desktop queue availability is tested only on delivery.

~~~powershell
$bin = (Resolve-Path .\target\release\pairtern.exe).Path
& $bin handoff doctor
if ($LASTEXITCODE -ne 0) { throw "Preflight failed" }
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$start = 'Return only a Rust function that checks Gregorian leap years. No tools.' |
    & $bin handoff develop | ConvertFrom-Json
$start
~~~

Read both `delivery_outcome` and `notification_status`. Queue acceptance does not prove the conversation has resumed. If interrupted, check `pending` before taking action. Never replay an existing delivery. The fixed notification carries only identifiers. Inspect late notifications first.

When recovering an interrupted original thread, remember that queue acceptance is separate from review: acceptance only queues the notification and does not mean the run was reviewed. Run `pairtern pending --summary` first to check counts only (no run IDs), then `pairtern pending --json` to locate `run_id`, and then `pairtern handoff inspect <RUN_ID>` to inspect the run without resending. An empty pending summary alone does not prove a successful review; an empty store outputs:

~~~json
{"total":0,"by_state":{},"has_inconsistent":false}
~~~

## Review independently

Use the original conversation and working directory. On a later turn, set `$id` from the event. Only the first successful claim returns a receipt. Store it privately if continuing in another process. Stop if another consumer claimed the run.

~~~powershell
$id = $start.run_id
& $bin handoff inspect $id
$grant = & $bin handoff claim $id | ConvertFrom-Json
if (-not $grant.claim_receipt) { throw "No new claim" }
$grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 |
    & $bin handoff evidence $id
~~~

Compare `untrusted_delivery_evidence.development` with `original_task_criteria`. Inspect before isolated testing. Supply your own `$decision`, nonempty `$reason` and `$evidence`. A successful delivery allows `accepted` or `rejected`. A failed one requires `failure_explained`.

~~~powershell
@{ claim_receipt = $grant.claim_receipt; decision = $decision
   reason = $reason; evidence = $evidence } |
    ConvertTo-Json -Compress -Depth 12 | & $bin handoff finish $id
& $bin handoff inspect $id
~~~

Confirm `ack_status` is `recorded`. If a resolution exists without ACK, verify records without submitting another decision. Applying reviewed code is separate.

## Propose edits to multiple files

Use this flow instead of `develop` for an edit task. From a trusted checkout, select one inclusive, 1-based range per file. Adjust the sample ranges to your sources. Use UTF-8 for both directions of the pipe. The offline preview includes the goal, rules, relative paths, ranges, full-file SHA-256 digests and selected text. Review it for secrets before dispatch.

~~~powershell
$plan = @{
    goal = 'Improve the public comments on these functions without changing behavior.'
    files = @(
        @{ path = 'src/query.rs'; first = 25; last = 45 }
        @{ path = 'src/bundle.rs'; first = 165; last = 188 }
    )
}
$package = $plan | ConvertTo-Json -Compress -Depth 5 | & $bin handoff pack
if ($LASTEXITCODE -ne 0) { throw "Review the selection" }
$package
~~~

Only direct Rust files in `src/` and `tests/` are supported, up to six files and 200 lines each. Use an encoded package under 32 KiB including the line ending. To send once, pipe the original preview unchanged using `$start = $package | & $bin handoff bundle | ConvertFrom-Json`. A changed source invalidates the package.

After the original conversation claims the run and reads the evidence, use `$grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 | & $bin handoff changes $id` **before** submitting a decision. This verifies one uniquely anchored replacement per excerpt in order. If any edit is invalid the command returns no changes. A successful response contains untrusted edits with zero-based UTF-8 byte offsets. It does not apply or execute code.

Review all edits and run independent tests in an isolated copy of the same snapshot. A separate trusted test runner is required. Never execute commands supplied by a proposal. The CLI does not automatically decide or acknowledge a review.

## Bounded worktree execution

Use `pairtern handoff worktree` to run one synchronous, bounded Gemini turn inside an **already provisioned separate linked Git worktree** while keeping `develop` and `bundle` proposal-only. Run the command from a **private store base directory** outside the linked worktree (and disjoint from its `.git` admin `gitdir`). PairTern never runs Git commands, never auto-applies changes back to your main checkout, and never auto-retries.

For Rust MSVC projects, launch PairTern from a configured developer shell. Check `Get-Command rustc.exe, link.exe` for the intended compiler and MSVC linker and verify that the process has the matching `LIB` and `INCLUDE`. A successful host build alone does not establish that AGY can find the linker.

`handoff worktree` reuses the same local `%USERPROFILE%\.pairtern-live\live.json` profile, pinned `agy.exe` (SHA-512) and `codex.exe` (SHA-256), `CODEX_THREAD_ID` origin routing, context checks (on both the profile root and the worktree), OAuth account hash, `gemini-4-neon-high` model check, quota check, and AGY's default `request-review` approval mode with CLI sandboxing and URL/MCP denials.

For **actual worktree development only** (`capture_agy`), PairTern restores normal Windows native tool discovery by reusing a sanitized host `PATH` (dropping empty, relative, UNC, current-working-directory, and worktree entries; keeping system directories and ensuring `%SystemRoot%\System32\WindowsPowerShell\v1.0`), plus `PATHEXT` and allowlisted build context (`LIB`, `INCLUDE`, `LIBPATH`, `CARGO_HOME`, `RUSTUP_HOME`, `RUSTUP_TOOLCHAIN`, and standard OS/program directories) when present. Blanket secret environment pass-through is never performed. Proposal (`develop`, `bundle`), preflight (`doctor`), and queue notifications (`codex.exe`) preserve their minimal `System32 + Windows` environment, executable pins, sandboxing, and `request-review` policy without any approval bypass or generic command allowlist.

Pass one strict JSON object on stdin (up to 64 KiB, all four fields required, no duplicate or unknown fields):

~~~json
{
  "worktree": "D:\\path\\to\\linked-worktree",
  "prompt": "Update src/lib.rs to add input validation without changing public signatures.",
  "allowed": ["src/lib.rs"],
  "timeout_secs": 120
}
~~~

- `worktree`: clean absolute local drive path to an existing linked Git worktree with a `.git` file `gitdir:` pointer disjoint from the store base.
- `prompt`: non-empty UTF-8 instruction (no NUL bytes; serialized task and worker prompt must fit within 32 KiB).
- `allowed`: non-empty list of unique safe repo-relative file paths (no `..`, backslashes, drive letters, `.git`, root `target`, or root `.local`).
- `timeout_secs`: integer in `1..=2700`.

Invalid stdin input is rejected with exit code `2` and safe JSON error code `invalid_request` before any profile lookup or store write.

After exclusive run reservation, PairTern captures independent before/after bounded SHA-256 snapshots of the worktree (including untracked and pre-existing dirty files; excluding `.git` admin, root `target`, and root `.local`; rejecting symlinks, junctions, and traversal), executes `capture_agy` once from the canonical worktree path, verifies nonempty in-scope changes, disallows deletions in MVP, runs independent content checks (nonempty valid UTF-8 without NUL bytes on changed files) and a snapshot stability recheck, and assesses the turn with `CapturedTurn::parse` and `assess`. On valid file delivery it delivers a bounded host-generated JSON summary (`pairtern.worktree.summary.v1` — session UUID, canonical path, before/after digests, changed paths/hashes, built-in file checks, and a separate untrusted `engineering_verification` block derived from the already-validated stream, with no raw transcript, no unrestricted stdout, and no source code) as `untrusted_delivery_evidence.development.proposal.text`. Existing validation errors (invalid stream, scope violation, deletions, content check failure, unstable worktree) remain `delivery_outcome: "failure"` with a safe error code. Notifications still carry only fixed identifiers and never include command outcomes or response excerpts.

### Inspect, claim, evidence, and what success means

`delivery_outcome: "success"` on `handoff worktree` (and `handoff inspect`) means **only** that bounded file delivery, host scope/hash/UTF-8 checks, snapshot stability, and stream validation succeeded so file evidence is available for independent review. It does **not** mean compilation or tests passed, and AGY `result.status: "SUCCESS"` is never equated with passing tests.

After `inspect` -> `claim` -> `evidence`, parse `untrusted_delivery_evidence.development.proposal.text` and inspect `engineering_verification` separately from `changes` and `checks`:

- `file_delivery_only`: valid in-scope file delivery with no build/test verification commands observed (model prose claims and arbitrary exit-0 commands never count).
- `native_verification_succeeded`: non-bypass native build **and** test commands succeeded after the last file edit (e.g., `cargo build`/`cargo test`, absolute quoted `rustc --test` plus the resulting test `.exe`, and `command_status` completions). Always labeled `untrusted_native_observation: true` and `independent_proof: false` — it is a native observation, not independent host proof.
- `blocked`: command execution could not run due to environment, shell, or sandbox/policy blocking (for example missing `powershell` in `%PATH%`), even if the final model response claims success. File evidence stays available for review.
- `failed_or_inconclusive`: build/test failed (non-zero exit or test/compile error), was incomplete or ambiguous (build only, 0 tests passed, missing output, stale after a later file edit, or ambiguous compound/piped command), or attempted `BypassSandbox: true` without clean non-bypass verification. Any `BypassSandbox: true` request is flagged (`sandbox_bypass_requested: true`) and never counted as verification.

`engineering_verification` retains only bounded counts, a safe reason code, up to 16 sanitized command outcomes (with truncation flagged), and a bounded, redacted, explicitly truncated untrusted `final_response_excerpt`. PairTern never executes parsed commands.

### Example (dispatch, inspect, claim, evidence, finish)

~~~powershell
$bin = (Resolve-Path .\target\release\pairtern.exe).Path
& $bin handoff doctor
if ($LASTEXITCODE -ne 0) { throw "Preflight failed" }

# Run from a private store base directory outside the linked worktree
$OutputEncoding = [Text.UTF8Encoding]::new($false)
$req = @{
    worktree     = 'D:\worktrees\pairtern-wt1'
    prompt       = 'Refine doc comments in src/query.rs without changing behavior.'
    allowed      = @('src/query.rs')
    timeout_secs = 180
}
$start = $req | ConvertTo-Json -Compress -Depth 4 |
    & $bin handoff worktree | ConvertFrom-Json
$start

# In the original Codex conversation (same private store base)
$id = $start.run_id
& $bin handoff inspect $id
$grant = & $bin handoff claim $id | ConvertFrom-Json
if (-not $grant.claim_receipt) { throw "No new claim" }
$ev = $grant.claim_receipt | ConvertTo-Json -Compress -Depth 12 |
    & $bin handoff evidence $id | ConvertFrom-Json
$ev.untrusted_delivery_evidence.development.proposal.text | ConvertFrom-Json

# Independently inspect the worktree diff and run your own trusted build/tests before deciding
@{ claim_receipt = $grant.claim_receipt; decision = 'accepted'
   reason = 'Reviewed worktree diff and ran independent checks'
   evidence = 'Verified hashes and local tests in linked worktree' } |
    ConvertTo-Json -Compress -Depth 12 | & $bin handoff finish $id
& $bin handoff inspect $id
~~~

### Trust boundaries and limitations

- **Content checks and native observations are not independent proof**: Built-in host checks verify only file scope, SHA-256 integrity, nonempty valid UTF-8 without NUL bytes, and snapshot stability. `engineering_verification` records untrusted native stream observations (`independent_proof: false`), never independent host verification. Always inspect the worktree diff and run a separate trusted build/test check before accepting or merging changes.
- **No project code execution**: PairTern never executes shell commands or model-provided commands for verification.
- **Process cleanup boundary**: On timeout or failure, PairTern terminates and reaps only the direct `agy.exe` child process (no Windows Job Object for detached descendants).
- **MVP scope constraints**: File deletions are explicitly disallowed, Git commands are never run, and root `target` and `.local` build/cache directories are excluded from snapshots.
- **Local account trust boundary**: The host supplies `CODEX_THREAD_ID`, `.pairtern/` records persist in plaintext under the store base, and `%USERPROFILE%\.pairtern-live\live.json` is trusted under the current Windows account. Use a dedicated linked worktree without secrets or untrusted agent instruction files.
