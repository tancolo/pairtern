# Live development and bounded worktree Quickstart (Windows)

English · [简体中文](live.zh-CN.md) · [Handoff](handoff.md) · [Development](development.md)

For the Windows ZIP, start with the [offline walkthrough](../README.md) and skip section 2. For live work, prepare the target environment and check the programs and profile in section 3.

## Permanent safety boundaries (P0-A and P0-B)

- **P0-A (No account, login, model, or quota management)**: PairTern never queries or modifies logins, identity, accounts, subscriptions, model availability, quota, or credentials across `setup`, `doctor`, `--print-profile`, `develop`, `bundle`, or `worktree`. It never binds accounts; it preserves only ignored legacy `account_sha256` key compatibility, executable file pins, and thread/session binding.
- **P0-B (No new spending, payment confirmation, or auto-retry)**: PairTern never performs, forwards, requests, or confirms new spending, upgrades, renewals, credits/overage enablement, top-ups, limit increases, payment-path changes, account auto-switches, or automatic retries after refusal. Runtime policy preserves `useG1Credits: false`, `modelProvider: ""`, terminal sandbox, native approvals, tool denials, fixed argv, and no auto-confirm. Conflicting structured payment, approval, or control requests inside provider streams (including inside `result` or nested `metadata`, even alongside `status: "SUCCESS"`) are rejected fail-closed before success is accepted. Any account or billing change must be performed manually by the user via the official app or web portal.

## 1. Target project environment

Prepare the tools required by the target project. For example, for a Windows x64 MSVC Rust target, open Visual Studio Developer PowerShell in the target folder and check the selected tools and environment.

~~~powershell
Get-Command rustup, rustc.exe, cargo.exe, link.exe, git.exe | Select-Object Name, Source
$env:LIB -ne $null; $env:INCLUDE -ne $null
$env:PAIRTERN_RUSTFMT = (rustup which rustfmt)
~~~

The target may select another Rust version. Check that the linker comes from MSVC and prepare the shell before starting the native host. Child processes inherit a filtered environment. No global PATH change is required.

## 2. Building PairTern from source only (Rust 1.101.0, Windows x64 MSVC)

Build and check both debug and release profiles from the repository root (pass `--config .local/offline.toml` when using a prepared local vendor directory):

~~~powershell
cargo fmt --all -- --check
cargo build --frozen
cargo clippy --frozen --all-targets -- -D warnings
cargo test --frozen --no-fail-fast
cargo build --release --frozen
cargo clippy --release --frozen --all-targets -- -D warnings
cargo test --release --frozen --no-fail-fast
~~~

Copy or pin the built `pairtern.exe` to a stable absolute private directory outside any worktree (for example, `D:\Private Tools\pairtern\pairtern.exe`) so later turns can reference the exact pinned executable safely even when paths contain spaces.

## 3. Select installations and recover after upgrades

**This build supports configuration and offline simulation. Live dispatch is paused.** No AGY release has sufficient evidence for all required spending controls, native approvals and event semantics. Both existing and new profiles are subject to this check. Even a matching version and digest cannot clear `provider_compatibility_unverified`. Live operations from section 4 onward are reference material only.

Live work requires Codex and **Google Antigravity CLI (agy)**. The desktop app, IDE and Gemini CLI cannot substitute for `agy.exe`. See [Google’s installation guide](https://antigravity.google/docs/getting-started/?tab=cli) if it is missing. Extract the ZIP to a private folder outside the project and open interactive PowerShell there.

~~~powershell
$bin = (Resolve-Path .\pairtern.exe).Path
& $bin setup
~~~

Use `setup --lang en` or `setup --lang zh-CN`. Setup checks LC_ALL, LC_MESSAGES and LANG in order and defaults to English. Missing programs return exit code 1 without saving. Offline simulation and the monitor remain available.

1. Verify the installation source, role and full path. For a read-only preview use `& $bin handoff doctor --print-profile`. It never runs candidates or writes the profile. Only matching pins populate the template. Keep this output private because it contains paths and digests.
2. Select by number or press M to enter a full path. Q or Enter cancels. Even one new candidate requires your confirmation. Type `SAVE` yourself only after verifying the files. Press Enter to cancel. Pipes, redirection and silent confirmation are rejected. A process with the same privileges could still simulate input.
3. PairTern computes AGY SHA-512 and Codex SHA-256. On first selection, AGY replacement, migration of a missing legacy version or an explicit `--agy`, confirmation allows one `--version` call on that file. Codex is never executed during setup. No copying hashes, manual version command or JSON editing is required.

**Missing installation** — Check that the file exists. Discovery checks recorded paths, filtered PATH, `%LOCALAPPDATA%\agy\bin` and a small set of installation folders. The current Codex host hint is displayed first and cannot override a valid selection. Duplicate paths retain their source labels. Files directly in the current folder, Git worktrees and paths through reparse points are excluded. For custom locations, supply either or both verified absolute paths. Replace the examples below with your paths.

~~~powershell
& $bin setup --agy 'D:\CLI Tools\agy.exe' --codex 'D:\CLI Tools\codex.exe'
~~~

**After an upgrade** — Run `setup` again. Unchanged valid pins need no confirmation. A Codex-only change preserves the recorded AGY version. Select a new location if the old one disappeared. Choose 3 to change Codex or specify `--codex` explicitly. Use `--agy` to refresh a stale version. Review context conflicts using the table below and keep personal settings intact.

The profile at `%USERPROFILE%\.pairtern-live\live.json` relies on Windows user-directory permissions. Setup rechecks the files and profile before atomically replacing the profile from the same directory. Failed writes leave the previous record intact. Review concurrent edits before proceeding. Legacy diagnostics fall back to `1.6.5` for a missing version. New profiles never inherit that default. Rewrites preserve optional Git pins and omit the ignored legacy account field. Digests detect changes but cannot prove initial provenance or protect against a peer able to rewrite both files and configuration.

### Reading diagnostics

Run this in ordinary PowerShell. Read the individual results before deciding whether preflight passed.

~~~powershell
$result = & $bin handoff doctor | ConvertFrom-Json
$result.doctor.checks | ConvertTo-Json -Depth 4
if ($LASTEXITCODE -ne 0 -or $result.ok -ne $true) { throw "Preflight blocked" }
~~~

- `doctor.local_ready` covers static local environment, profile, executable pins and context checks. Each status is `pass`, `warning`, `fail` or `not_checked`. A missing legacy version field produces a warning.
- Without a thread, local results remain available with top-level `ok=false`, `diagnostic_code=environment_missing` and exit 1. Return to the original trusted Codex session. Never set `CODEX_THREAD_ID` manually. Only after thread and prerequisite checks pass does the pinned program run once with `--version`.
- `doctor.preflight_ok` mirrors top-level `ok`. Success covers this preflight only. It cannot establish worktree readiness, queue availability, model access or billing conditions. Stop before dispatch if spending restrictions, approvals or the event protocol are unverified for the version.

|Check|Next step|
|---|---|
|profile|Check private profile existence, read access, the 8192-byte limit, JSON format and pins.|
|codex, agy, version|Distinguish missing, inaccessible and invalid paths from changed digests and version mismatches. Verify location, access and source before changing pins.|
|instructions, hooks|Review global instructions under `.gemini` and its config folder, and hooks.json under config or antigravity-cli. Keep personal files intact.|
|settings|Review `.gemini/antigravity-cli/settings.json`. Only colorScheme, trustedWorkspaces, useG1Credits and modelProvider are allowed. Check for malformed content, unknown keys, credit conflicts or provider overrides. Keep spending restrictions intact.|
|workspace|Check the private `.pairtern-live` root and ancestors for instructions, agent directories, hooks and shadowed docker.exe. The actual worktree is checked separately.|

## 4. Clean linked worktree and stable private store root

Prepare a dedicated, **clean** linked Git worktree disjoint from both your main checkout and your stable private store/dispatch directories (`--store-root <DIR>`). All examples below use safe spaced paths to illustrate proper quoting:

~~~powershell
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$worktree    = 'D:\Worktrees\pairtern task 039'

New-Item -ItemType Directory -Force -Path $store, $dispatchDir | Out-Null

# From your main repository checkout:
git worktree add -b wt/task-039 "$worktree" HEAD
git -C "$worktree" status --short
~~~

- **Explicit `--store-root <DIR>`**: supported across `status`, `pending`, `simulate`, and `handoff` commands (accepted before or after the subcommand). Omit `--store-root` to preserve the legacy `cwd` default. Relative paths, UNC paths, traversal, symlinks, junctions, and reparse points are rejected with exit code `2` and zero writes.
- **Clean exclusive real linked worktree**: new production `handoff worktree` runs verify canonical linked identity (`rev-parse`, `worktree list --porcelain`, `commondir`, `HEAD`, `gitdir` back-pointer, and admin guard files including `info/exclude`, `config`, `config.worktree`, and `info/attributes`) via fixed read-only Git (`--no-optional-locks`, `-c core.fsmonitor=false`, isolated env, no shell or project scripts), require a clean baseline (`worktree_dirty` if dirty), and hold an exclusive per-worktree lock under `<store_root>\.pairtern\locks\`.
- **Trusted project instructions vs isolation**: in worktree mode, regular non-reparse UTF-8 `AGENTS.md` and `GEMINI.md` files inside the linked worktree root are permitted. Project hooks/settings/agent directories (`.gemini`, `.agent`, `.agents`, `hooks.json`) inside the worktree are rejected (`workspace_hooks_or_settings`), and any instruction/agent/hooks files in ancestor directories above the worktree are rejected (`ancestor_context_risk`). Proposal mode (`doctor`, `develop`, `bundle`) stays strictly minimal.

## 5. One asynchronous bounded dispatch (Windows PowerShell)

Dispatch **once** asynchronously from the original trusted Codex conversation using `Start-Process -WindowStyle Hidden -PassThru` (no `-Wait`, no polling loop, no resend). The spawned process inherits the dynamic current `$env:CODEX_THREAD_ID`, writes its own private stdout/stderr logs outside the worktree and outside `.pairtern/`, and queues a fixed identifier notification back to the **same** thread when finished:

~~~powershell
if ([string]::IsNullOrWhiteSpace($env:CODEX_THREAD_ID)) {
    throw 'CODEX_THREAD_ID must be present in the current trusted Codex session.'
}

$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$worktree    = 'D:\Worktrees\pairtern task 039'

New-Item -ItemType Directory -Force -Path $store, $dispatchDir | Out-Null

$dispatchId = [guid]::NewGuid().ToString('N')
$reqFile    = Join-Path $dispatchDir "worktree-$dispatchId.request.json"
$outFile    = Join-Path $dispatchDir "worktree-$dispatchId.stdout.json"
$errFile    = Join-Path $dispatchDir "worktree-$dispatchId.stderr.log"

$reqJson = @{
    worktree     = $worktree
    prompt       = 'Refine doc comments in src/query.rs without changing behavior.'
    allowed      = @('src/query.rs')
    timeout_secs = 180
} | ConvertTo-Json -Compress -Depth 4

# Write strict UTF-8 without BOM to a unique private input file.
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
[System.IO.File]::WriteAllText($reqFile, $reqJson, $utf8NoBom)

# Quote spaced paths explicitly for Windows PowerShell 5.1 Start-Process.
$argList = '--store-root "{0}" handoff worktree' -f $store

$proc = Start-Process -FilePath $bin `
    -ArgumentList $argList `
    -WorkingDirectory $store `
    -RedirectStandardInput $reqFile `
    -RedirectStandardOutput $outFile `
    -RedirectStandardError $errFile `
    -WindowStyle Hidden `
    -PassThru

# Record the background handle metadata and end the turn immediately.
# Do NOT pass -Wait, do NOT poll in a loop, and do NOT resend.
[pscustomobject]@{
    pid         = $proc.Id
    dispatch_id = $dispatchId
    request     = $reqFile
    stdout_log  = $outFile
    stderr_log  = $errFile
}
~~~

- **One-shot P0-B behavior**: never retry automatically on timeout, refusal, permission denial, or payment/approval request. Conflicting structured control/payment fields (such as `payment: {confirmation_required: true}`, `approval_request: true`, aliases, or nested metadata controls) inside provider output are rejected before success is accepted, while normal token usage, harmless prose mentioning billing, `0 errors` stderr in worktree mode, and benign non-control metadata remain valid.
- **Strict stdin**: up to 64 KiB, all four fields required, no duplicate or unknown keys. Invalid requests exit with code `2` (`invalid_request`) and zero writes.
- **Actual Git-verified ignore boundaries**: post-capture verification checks `.git`/`HEAD`/admin-guard stability and runs fixed read-only Git `status --porcelain=v1 -z --untracked-files=all --ignored=matching` (never project scripts or external filters). Build/cache artifacts already ignored under **unchanged** existing rules (for example `__pycache__/unit.pyc`, `target/`, or `node_modules/`) are not hashed, do not count against snapshot limits or delivery, and do not cause false `git_hidden_or_ignored_change` failures. PairTern never assumes an invisible path is ignored without positive Git evidence: untracked invisible files fail `git_hidden_or_ignored_change`, and any ignore-rule drift (modified/added/self-ignoring root or nested `.gitignore`, `.gitattributes`, `.gitmodules`, or admin `info/exclude`/`config`/`config.worktree` changes) rejects newly hidden files (`ignore_rules_hid_files` or `worktree_git_changed`). When trusted Git evidence is unavailable, the offline fallback stays conservative.

## 6. Same-thread wake and notification recovery without polling

Do **not** poll in a loop while waiting for completion. Wait for the fixed identifier notification queued to the **same** original thread (`CODEX_THREAD_ID`). Queue acceptance (`notification_status: "accepted"`) means **only** that the notification was queued—not that the run was reviewed.

In the wake turn (or when recovering an interrupted session without resending), re-bind `$bin` and `$store` and inspect state read-only:

~~~powershell
$bin   = 'D:\Private Tools\pairtern\pairtern.exe'
$store = 'D:\Private Store\pairtern state'

& $bin --store-root $store pending --summary
& $bin --store-root $store pending --json

# Copy the run_id from the wake notification or `pending --json` output:
$id = '<RUN_ID_FROM_NOTICE_OR_PENDING>'
& $bin --store-root $store handoff inspect $id
~~~

`pending --summary` outputs counts only (no run IDs; empty store outputs `{"total":0,"by_state":{},"has_inconsistent":false}`), `pending --json` lists `run_id` and `verify_ack_only`, and `handoff inspect` verifies records read-only without ever resending.

## 7. Claim once and persist receipt for review

Claim exclusively **once** from the bound origin conversation and the same `--store-root`. Stop immediately if the run was already claimed. Save `claim_receipt` to a private file outside `.pairtern/` and outside the worktree so a later turn can finish cleanly after independent review:

~~~powershell
$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$id          = '<RUN_ID_FROM_NOTICE_OR_PENDING>'

$grant = & $bin --store-root $store handoff claim $id | ConvertFrom-Json
if ($LASTEXITCODE -ne 0 -or -not $grant.claim_receipt) {
    throw "Already claimed or unavailable"
}

$receiptFile = Join-Path $dispatchDir "claim-$id.json"
$receiptJson = $grant.claim_receipt | ConvertTo-Json -Compress -Depth 12
[System.IO.File]::WriteAllText($receiptFile, $receiptJson, [System.Text.UTF8Encoding]::new($false))

$OutputEncoding = [Text.UTF8Encoding]::new($false)
$ev = $receiptJson | & $bin --store-root $store handoff evidence $id | ConvertFrom-Json
$ev
~~~

## 8. Failure evidence (behind claim/evidence)

When `delivery_outcome` is `"failure"`, notifications remain unchanged fixed identifier notices (never leaking paths, digests, or session IDs). After `claim` -> `evidence`, inspect `untrusted_delivery_evidence.development.failure` (preserving static failure codes such as `out_of_scope_change`, `deletions_not_allowed`, `content_check_failed`, `worktree_git_mismatch`, `worktree_unstable`, `provider_binding`, `control_request_rejected`) and optional bounded `failure_details` (`pairtern.worktree.failure.v1`):

- `stage`: failure stage (`prelaunch_recheck`, `capture`, `stream_validation`, `git_verification`, `scope_check`, `content_check`, `stability_recheck`, `summary_encoding`).
- `validated_session`: canonical session UUID only if `init` passed strict validation.
- `offending_paths` (and `offending_paths_truncated`): up to 16 safe repo-relative paths.
- `baseline_digest` / `observed_digest`, `incomplete`, and safe `detail_code` explaining any equivalence gap (such as `ignore_rules_hid_files`, `git_hidden_or_ignored_change`, or `git_only_index_or_mode_change`).

Historical failure records without `failure_details` remain valid and readable.

## 9. Independent review

For successful file delivery (`delivery_outcome: "success"`), parse `untrusted_delivery_evidence.development.proposal.text`. New runs emit `pairtern.worktree.summary.v2` (historical `pairtern.worktree.summary.v1` records remain readable):

- `changes` and `checks`: host-verified SHA-256 digests, scope, UTF-8/no-NUL content checks, stability recheck, and `git_linked_worktree_equivalent`. Ignored build outputs are never counted as delivery.
- `native_observation` (`pairtern.native.observation.v2`): bounded, redacted native stream facts (`source`, step correlation, redacted command summary, known exit code or `exit_code_unknown`, `sandbox_bypass_requested`, `file_mutation_after_last_command`, `benign_metadata_events`, `stderr_bytes_observed`, truncation flags, and redacted untrusted `final_response_excerpt`). It **never** parses shell syntax, **never** classifies tests, and **always** sets `untrusted_native_observation: true`, `independent_proof: false`, and `claims_final_verification: false`.

Always inspect the actual linked worktree diff (`git -C "$worktree" diff`) and run your own trusted build, Clippy, and tests independently before deciding.

## 10. Explicit decision, finish, and ACK

Choose `$decision`, `$reason`, and `$evidence` **explicitly after independent review**—never hardcode acceptance (`accepted` or `rejected` only when `delivery_outcome` is `"success"`; `failure_explained` only when `delivery_outcome` is `"failure"`). Because `$receiptFile` was saved in Section 7, this step works cleanly in a separate turn:

~~~powershell
$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$id          = '<RUN_ID_FROM_NOTICE_OR_PENDING>'
$receiptFile = Join-Path $dispatchDir "claim-$id.json"

# Replace these three placeholders ONLY after completing your independent review:
$decision = '<CHOOSE: accepted | rejected | failure_explained>'
$reason   = '<CONCISE_INDEPENDENT_REVIEW_REASON>'
$evidence = '<CONCISE_INDEPENDENT_CHECK_EVIDENCE>'

if ($decision -notin @('accepted', 'rejected', 'failure_explained')) {
    throw "Set `$decision explicitly to accepted, rejected, or failure_explained after review."
}

$claimReceipt = [System.IO.File]::ReadAllText($receiptFile, [System.Text.UTF8Encoding]::new($false)) |
    ConvertFrom-Json

$OutputEncoding = [Text.UTF8Encoding]::new($false)
@{
    claim_receipt = $claimReceipt
    decision      = $decision
    reason        = $reason
    evidence      = $evidence
} | ConvertTo-Json -Compress -Depth 12 |
    & $bin --store-root $store handoff finish $id

& $bin --store-root $store handoff inspect $id
~~~

Confirm `ack_status` is `"recorded"`. **ACK means handled, not accepted.** If `run_state` is `ack_pending` (`verify_ack_only: true`), verify persisted records only and never re-review.

## 11. Separately authorized integration

PairTern never merges, commits, stages, pushes, or switches Git branches. After a run is independently reviewed and accepted, integrate changes from the linked worktree back to your main branch in a separate, explicitly authorized Git operation, then remove or recreate the linked worktree before starting a new task.

## Proposal-only modes (`handoff develop` and `handoff bundle`)

For text-only proposals with strict tool denials (`toolPermission: "strict"` and all tools denied), conflicting control/payment rejection, and minimal environment/context isolation:

~~~powershell
$bin   = 'D:\Private Tools\pairtern\pairtern.exe'
$store = 'D:\Private Store\pairtern state'
$OutputEncoding = [Text.UTF8Encoding]::new($false)

$start = 'Return only a Rust function that checks Gregorian leap years. No tools.' |
    & $bin --store-root $store handoff develop | ConvertFrom-Json
$start
~~~

For multi-file Rust source excerpts (`src/` and `tests/`, up to 6 files, 200 lines each, under 32 KiB):

~~~powershell
$bin         = 'D:\Private Tools\pairtern\pairtern.exe'
$store       = 'D:\Private Store\pairtern state'
$dispatchDir = 'D:\Private Store\pairtern dispatch'
$OutputEncoding = [Text.UTF8Encoding]::new($false)

$plan = @{
    goal = 'Improve the public comments on these functions without changing behavior.'
    files = @(
        @{ path = 'src/query.rs'; first = 25; last = 45 }
        @{ path = 'src/bundle.rs'; first = 165; last = 188 }
    )
}
$package = $plan | ConvertTo-Json -Compress -Depth 5 | & $bin handoff pack
if ($LASTEXITCODE -ne 0) { throw "Review the selection" }
$start = $package | & $bin --store-root $store handoff bundle | ConvertFrom-Json

# In the review turn after claiming and saving claim-$id.json, validate candidate edits before finish:
$id = '<RUN_ID_FROM_NOTICE_OR_PENDING>'
$receiptJson = [System.IO.File]::ReadAllText((Join-Path $dispatchDir "claim-$id.json"), [System.Text.UTF8Encoding]::new($false))
$receiptJson | & $bin --store-root $store handoff changes $id
~~~

## Trust boundaries and limitations

- **P0-A and P0-B**: PairTern never queries/modifies accounts, logins, models, or quota, and never authorizes, forwards, confirms, or retries spending/payment/approval requests; all account or billing changes are strictly manual by the user via official app/web.
- **Not independent proof**: built-in worktree checks verify file integrity, scope, and read-only Git/snapshot equivalence only; `native_observation` records untrusted native facts (`independent_proof: false`, `claims_final_verification: false`).
- **Actual ignore boundaries**: only paths positively reported as ignored by fixed read-only Git under unchanged rules are skipped as caches (never counted as delivery); invisible paths without Git ignore evidence and newly hidden paths from rule/admin drift fail closed; offline snapshot-only mode stays conservative.
- **No arbitrary shell or project scripts**: PairTern runs only fixed read-only Git subcommands with `--no-optional-locks` and `core.fsmonitor=false`, never shell parsers, external filters, or project hooks/scripts.
- **Process cleanup boundary**: on timeout or failure, PairTern kills and reaps only the direct child process (no Windows Job Object for detached descendants).
- **Local account trust boundary**: `CODEX_THREAD_ID` is injected by the host, `.pairtern/` records persist in plaintext under the store root, and `%USERPROFILE%\.pairtern-live\live.json` relies on local Windows account trust.
